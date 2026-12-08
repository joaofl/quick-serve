use dhcp4r::{options, packet, server};

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};
use std::ops::Add;
use log::{debug, info};


// Server configuration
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


/// A minimal DHCP server handing out addresses in the server's own /24
///
/// With the server at `a.b.c.d`, clients get `a.b.c.100` to `a.b.c.199`
/// (the server's own address excluded), with the server as their router.
pub struct DhcpServer {
    pub leases: HashMap<Ipv4Addr, ([u8; 6], Instant)>,
    pub last_lease: u32,
    pub server_ip: Ipv4Addr,
    pool_start: u32,
    pool_len: u32,
}


impl server::Handler for DhcpServer {
    fn handle_request(&mut self, server: &server::Server, in_packet: packet::Packet) {

        debug!("Request received");
        crate::servers::stats::stats(&crate::servers::Protocol::Dhcp).add_request();

        match in_packet.message_type() {
            Ok(options::MessageType::Discover) => {
                // Prefer client's choice if available
                if let Some(options::DhcpOption::RequestedIpAddress(addr)) =
                    in_packet.option(options::REQUESTED_IP_ADDRESS)
                {
                    let addr = *addr;
                    if self.available(&in_packet.chaddr, &addr) {
                        reply(server, self.server_ip, options::MessageType::Offer, in_packet, &addr);
                        return;
                    }
                }
                // Otherwise prefer existing (including expired if available)
                if let Some(ip) = self.current_lease(&in_packet.chaddr) {
                    reply(server, self.server_ip, options::MessageType::Offer, in_packet, &ip);
                    return;
                }
                // Otherwise choose a free ip if available
                for _ in 0..self.pool_len {
                    self.last_lease = (self.last_lease + 1) % self.pool_len;
                    let candidate: Ipv4Addr = (self.pool_start + self.last_lease).into();
                    if self.available(&in_packet.chaddr, &candidate) {
                        reply(server, self.server_ip, options::MessageType::Offer, in_packet, &candidate);
                        break;
                    }
                }
            }

            Ok(options::MessageType::Request) => {
                // Ignore requests to alternative DHCP server
                if !server.for_this_server(&in_packet) {
                    return;
                }
                let req_ip = match in_packet.option(options::REQUESTED_IP_ADDRESS) {
                    Some(options::DhcpOption::RequestedIpAddress(x)) => *x,
                    _ => in_packet.ciaddr,
                };
                if !&self.available(&in_packet.chaddr, &req_ip) {
                    nak(server, in_packet, "Requested IP not available");
                    return;
                }
                let mac = in_packet.chaddr;
                self.leases.insert(
                    req_ip,
                    (mac, Instant::now().add(
                        Duration::new(LEASE_DURATION_SECS as u64, 0))
                    ),
                );
                reply(server, self.server_ip, options::MessageType::Ack, in_packet, &req_ip);
                info!("leased {} to {}", req_ip, format_mac(&mac));
            }

            Ok(options::MessageType::Release) | Ok(options::MessageType::Decline) => {
                // Ignore requests to alternative DHCP server
                if !server.for_this_server(&in_packet) {
                    return;
                }
                if let Some(ip) = self.current_lease(&in_packet.chaddr) {
                    self.leases.remove(&ip);
                }
            }

            // TODO - not necessary but support for dhcp4r::INFORM might be nice
            _ => {}
        }
    }
}

impl DhcpServer {
    /// A server at `server_ip` handing out `range` (first and last address),
    /// by default `.100` to `.199` of the server's /24
    pub fn new(server_ip: Ipv4Addr, range: Option<(Ipv4Addr, Ipv4Addr)>) -> Self {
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
        }
    }

    /// First and last address of the pool
    pub fn pool_range(&self) -> (Ipv4Addr, Ipv4Addr) {
        (self.pool_start.into(), (self.pool_start + self.pool_len - 1).into())
    }

    fn available(&self, chaddr: &[u8; 6], addr: &Ipv4Addr) -> bool {
        let pos: u32 = (*addr).into();
        pos >= self.pool_start
            && pos < self.pool_start + self.pool_len
            && *addr != self.server_ip
            && match self.leases.get(addr) {
                Some(x) => x.0 == *chaddr || Instant::now().gt(&x.1),
                None => true,
            }
    }

    fn current_lease(&self, chaddr: &[u8; 6]) -> Option<Ipv4Addr> {
        for (i, v) in &self.leases {
            if &v.0 == chaddr {
                return Some(*i);
            }
        }
        None
    }
}

fn reply(
    s: &server::Server,
    router: Ipv4Addr,
    msg_type: options::MessageType,
    req_packet: packet::Packet,
    offer_ip: &Ipv4Addr,
) {
    let _ = s.reply(
        msg_type,
        vec![
            options::DhcpOption::IpAddressLeaseTime(LEASE_DURATION_SECS),
            options::DhcpOption::SubnetMask(SUBNET_MASK),
            options::DhcpOption::Router(vec![router]),
            options::DhcpOption::DomainNameServer(DNS_IPS.to_vec()),
        ],
        *offer_ip,
        req_packet,
    );
    if msg_type == options::MessageType::Offer {
        info!("offered {:?}", offer_ip);
    }
}

fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter().map(|b| format!("{:02x}", b)).collect::<Vec<_>>().join(":")
}

fn nak(s: &server::Server, req_packet: packet::Packet, message: &str) {
    let _ = s.reply(
        options::MessageType::Nak,
        vec![options::DhcpOption::Message(message.to_string())],
        Ipv4Addr::new(0, 0, 0, 0),
        req_packet,
    );
}



