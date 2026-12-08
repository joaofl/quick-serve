//! The DHCP logic: leases, and the replies to send. The socket is handled by
//! `dhcp.rs`, so this part is plain code, tested below.

use dhcp4r::options::{self, DhcpOption, MessageType, RawDhcpOption};
use dhcp4r::packet::Packet;

use log::{debug, info};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

const LEASE_DURATION_SECS: u32 = 7200;
/// Host part of the first and last address handed out by default, within the
/// server's /24
const DEFAULT_POOL_HOSTS: (u8, u8) = (100, 199);
const SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const DNS_IPS: [Ipv4Addr; 2] = [
    // Cloudflare and Google public DNS servers
    Ipv4Addr::new(1, 1, 1, 1),
    Ipv4Addr::new(8, 8, 8, 8),
];
/// DHCP options of network boot (RFC 2132)
const TFTP_SERVER_NAME: u8 = 66;
const BOOTFILE_NAME: u8 = 67;
/// Where the boot file name goes in a BOOTP packet, which bootloaders (U-Boot,
/// PXE ROMs) read along with the "next server" address
const FILE_FIELD: std::ops::Range<usize> = 108..236;

/// A reply to send: the encoded packet, and whether it must be broadcast
pub struct Reply {
    pub bytes: Vec<u8>,
    pub broadcast: bool,
}

/// A minimal DHCP server handing out addresses in the server's own /24
///
/// With the server at `a.b.c.d`, clients get `a.b.c.100` to `a.b.c.199` by
/// default (the server's own address excluded), with the server as their
/// router. With a boot file, clients are told to fetch it from the server
/// over TFTP, to boot from the network.
pub struct DhcpServer {
    leases: HashMap<Ipv4Addr, ([u8; 6], Instant)>,
    last_lease: u32,
    server_ip: Ipv4Addr,
    pool_start: u32,
    pool_len: u32,
    boot_file: Option<String>,
}

impl DhcpServer {
    /// A server at `server_ip` handing out `range` (first and last address),
    /// by default `.100` to `.199` of the server's /24
    pub fn new(server_ip: Ipv4Addr, range: Option<(Ipv4Addr, Ipv4Addr)>, boot_file: Option<String>) -> Self {
        let o = server_ip.octets();
        let (first, last) = range.unwrap_or((
            Ipv4Addr::new(o[0], o[1], o[2], DEFAULT_POOL_HOSTS.0),
            Ipv4Addr::new(o[0], o[1], o[2], DEFAULT_POOL_HOSTS.1),
        ));
        let (first, last) = (u32::from(first), u32::from(last).max(u32::from(first)));
        DhcpServer {
            leases: HashMap::new(),
            last_lease: 0,
            server_ip,
            pool_start: first,
            pool_len: last - first + 1,
            boot_file: boot_file.filter(|f| !f.trim().is_empty()),
        }
    }

    /// First and last address of the pool
    pub fn pool_range(&self) -> (Ipv4Addr, Ipv4Addr) {
        (self.pool_start.into(), (self.pool_start + self.pool_len - 1).into())
    }

    /// Answers a request from a client, if it needs an answer
    pub fn handle(&mut self, request: &Packet) -> Option<Reply> {
        debug!("Request received");
        crate::servers::stats::stats(&crate::servers::Protocol::Dhcp).add_request();

        match request.message_type() {
            Ok(MessageType::Discover) => {
                let ip = self.choose_address(request)?;
                info!("offered {} to {}", ip, format_mac(&request.chaddr));
                Some(self.reply(MessageType::Offer, request, ip))
            }

            Ok(MessageType::Request) => {
                // Ignore requests to another DHCP server
                if !self.for_this_server(request) {
                    return None;
                }
                let ip = match request.option(options::REQUESTED_IP_ADDRESS) {
                    Some(DhcpOption::RequestedIpAddress(x)) => *x,
                    _ => request.ciaddr,
                };
                if !self.available(&request.chaddr, &ip) {
                    return Some(self.nak(request, "Requested IP not available"));
                }
                let mac = request.chaddr;
                self.leases.insert(ip, (mac, Instant::now() + Duration::from_secs(LEASE_DURATION_SECS as u64)));
                match &self.boot_file {
                    Some(file) => info!("leased {} to {}, to boot {}", ip, format_mac(&mac), file),
                    None => info!("leased {} to {}", ip, format_mac(&mac)),
                }
                Some(self.reply(MessageType::Ack, request, ip))
            }

            Ok(MessageType::Release) | Ok(MessageType::Decline) => {
                if self.for_this_server(request) {
                    if let Some(ip) = self.current_lease(&request.chaddr) {
                        self.leases.remove(&ip);
                    }
                }
                None
            }

            _ => None,
        }
    }

    /// The address to offer: the one the client asks for, else the one it
    /// had, else the next free one
    fn choose_address(&mut self, request: &Packet) -> Option<Ipv4Addr> {
        if let Some(DhcpOption::RequestedIpAddress(addr)) = request.option(options::REQUESTED_IP_ADDRESS) {
            if self.available(&request.chaddr, addr) {
                return Some(*addr);
            }
        }
        if let Some(ip) = self.current_lease(&request.chaddr) {
            return Some(ip);
        }
        for _ in 0..self.pool_len {
            self.last_lease = (self.last_lease + 1) % self.pool_len;
            let candidate: Ipv4Addr = (self.pool_start + self.last_lease).into();
            if self.available(&request.chaddr, &candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn for_this_server(&self, request: &Packet) -> bool {
        matches!(request.option(options::SERVER_IDENTIFIER), Some(DhcpOption::ServerIdentifier(ip)) if *ip == self.server_ip)
    }

    fn available(&self, chaddr: &[u8; 6], addr: &Ipv4Addr) -> bool {
        let pos: u32 = (*addr).into();
        pos >= self.pool_start
            && pos < self.pool_start + self.pool_len
            && *addr != self.server_ip
            && match self.leases.get(addr) {
                Some(x) => x.0 == *chaddr || Instant::now() > x.1,
                None => true,
            }
    }

    fn current_lease(&self, chaddr: &[u8; 6]) -> Option<Ipv4Addr> {
        self.leases.iter().find(|(_, v)| &v.0 == chaddr).map(|(ip, _)| *ip)
    }

    fn reply(&self, msg_type: MessageType, request: &Packet, offer_ip: Ipv4Addr) -> Reply {
        let mut opts = vec![
            DhcpOption::IpAddressLeaseTime(LEASE_DURATION_SECS),
            DhcpOption::SubnetMask(SUBNET_MASK),
            DhcpOption::Router(vec![self.server_ip]),
            DhcpOption::DomainNameServer(DNS_IPS.to_vec()),
        ];
        if let Some(file) = &self.boot_file {
            opts.push(raw(TFTP_SERVER_NAME, self.server_ip.to_string().into_bytes()));
            opts.push(raw(BOOTFILE_NAME, file.as_bytes().to_vec()));
        }
        // The next server, to fetch the boot file from
        let siaddr = if self.boot_file.is_some() { self.server_ip } else { Ipv4Addr::UNSPECIFIED };
        self.encode(msg_type, request, offer_ip, siaddr, opts)
    }

    fn nak(&self, request: &Packet, message: &str) -> Reply {
        let opts = vec![DhcpOption::Message(message.to_string())];
        self.encode(MessageType::Nak, request, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED, opts)
    }

    fn encode(&self, msg_type: MessageType, request: &Packet, yiaddr: Ipv4Addr, siaddr: Ipv4Addr, extra: Vec<DhcpOption>) -> Reply {
        let mut opts = vec![DhcpOption::DhcpMessageType(msg_type), DhcpOption::ServerIdentifier(self.server_ip)];
        opts.extend(extra);
        // Only what the client asked for, if it said
        if let Some(DhcpOption::ParameterRequestList(wanted)) = request.option(options::PARAMETER_REQUEST_LIST) {
            dhcp4r::server::filter_options_by_req(&mut opts, wanted);
        }
        let packet = Packet {
            reply: true,
            hops: 0,
            xid: request.xid,
            secs: 0,
            broadcast: request.broadcast,
            ciaddr: if msg_type == MessageType::Nak { Ipv4Addr::UNSPECIFIED } else { request.ciaddr },
            yiaddr,
            siaddr,
            giaddr: request.giaddr,
            chaddr: request.chaddr,
            options: opts,
        };
        let mut buf = [0u8; 1500];
        let mut bytes = packet.encode(&mut buf).to_vec();
        if let (Some(file), true) = (&self.boot_file, msg_type != MessageType::Nak) {
            // NUL-terminated, so at most 127 bytes
            let name = &file.as_bytes()[..file.len().min(FILE_FIELD.len() - 1)];
            bytes[FILE_FIELD.start..FILE_FIELD.start + name.len()].copy_from_slice(name);
        }
        Reply { bytes, broadcast: request.broadcast }
    }
}

fn raw(code: u8, data: Vec<u8>) -> DhcpOption {
    DhcpOption::Unrecognized(RawDhcpOption { code, data })
}

fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter().map(|b| format!("{:02x}", b)).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 1);
    const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];

    fn request(msg_type: MessageType, extra: Vec<DhcpOption>) -> Packet {
        let mut options = vec![DhcpOption::DhcpMessageType(msg_type)];
        options.extend(extra);
        Packet {
            reply: false,
            hops: 0,
            xid: 42,
            secs: 0,
            broadcast: false,
            ciaddr: Ipv4Addr::UNSPECIFIED,
            yiaddr: Ipv4Addr::UNSPECIFIED,
            siaddr: Ipv4Addr::UNSPECIFIED,
            giaddr: Ipv4Addr::UNSPECIFIED,
            chaddr: MAC,
            options,
        }
    }

    fn decode(reply: &Reply) -> Packet {
        Packet::from(&reply.bytes).unwrap_or_else(|_| panic!("invalid reply"))
    }

    fn raw_option(p: &Packet, code: u8) -> Option<Vec<u8>> {
        p.options.iter().find(|o| o.code() == code).map(|o| o.to_raw().data)
    }

    #[test]
    fn test_offer_then_ack() {
        let mut server = DhcpServer::new(SERVER, None, None);
        let offer = decode(&server.handle(&request(MessageType::Discover, vec![])).unwrap());
        assert!(offer.message_type() == Ok(MessageType::Offer));
        assert_eq!(offer.yiaddr, Ipv4Addr::new(192, 168, 10, 101));
        assert_eq!(offer.siaddr, Ipv4Addr::UNSPECIFIED, "no next server without a boot file");

        let req = request(MessageType::Request, vec![
            DhcpOption::ServerIdentifier(SERVER),
            DhcpOption::RequestedIpAddress(offer.yiaddr),
        ]);
        let ack = decode(&server.handle(&req).unwrap());
        assert!(ack.message_type() == Ok(MessageType::Ack));
        assert_eq!(ack.yiaddr, offer.yiaddr);
    }

    #[test]
    fn test_requests_to_other_servers_are_ignored() {
        let mut server = DhcpServer::new(SERVER, None, None);
        let req = request(MessageType::Request, vec![
            DhcpOption::ServerIdentifier(Ipv4Addr::new(192, 168, 10, 2)),
            DhcpOption::RequestedIpAddress(Ipv4Addr::new(192, 168, 10, 150)),
        ]);
        assert!(server.handle(&req).is_none());
    }

    #[test]
    fn test_boot_file() {
        let mut server = DhcpServer::new(SERVER, None, Some("boot/zImage".into()));
        let reply = server.handle(&request(MessageType::Discover, vec![])).unwrap();
        let offer = decode(&reply);

        // The BOOTP fields, for U-Boot and PXE ROMs
        assert_eq!(offer.siaddr, SERVER);
        assert_eq!(&reply.bytes[FILE_FIELD.start..FILE_FIELD.start + 12], b"boot/zImage\0");
        // And the DHCP options
        assert_eq!(raw_option(&offer, TFTP_SERVER_NAME), Some(b"192.168.10.1".to_vec()));
        assert_eq!(raw_option(&offer, BOOTFILE_NAME), Some(b"boot/zImage".to_vec()));
    }

    #[test]
    fn test_only_requested_options_are_sent() {
        let mut server = DhcpServer::new(SERVER, None, Some("zImage".into()));
        let prl = DhcpOption::ParameterRequestList(vec![options::SUBNET_MASK, BOOTFILE_NAME]);
        let offer = decode(&server.handle(&request(MessageType::Discover, vec![prl])).unwrap());
        assert!(raw_option(&offer, BOOTFILE_NAME).is_some());
        assert!(raw_option(&offer, TFTP_SERVER_NAME).is_none(), "not asked for");
        assert!(raw_option(&offer, options::ROUTER).is_none(), "not asked for");
        // The BOOTP fields are always there
        assert_eq!(offer.siaddr, SERVER);
    }

    #[test]
    fn test_unavailable_address_is_refused() {
        let mut server = DhcpServer::new(SERVER, Some((Ipv4Addr::new(192, 168, 10, 50), Ipv4Addr::new(192, 168, 10, 60))), None);
        let req = request(MessageType::Request, vec![
            DhcpOption::ServerIdentifier(SERVER),
            DhcpOption::RequestedIpAddress(Ipv4Addr::new(192, 168, 10, 100)),
        ]);
        let nak = decode(&server.handle(&req).unwrap());
        assert!(nak.message_type() == Ok(MessageType::Nak));
    }
}
