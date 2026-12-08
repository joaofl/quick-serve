//! DHCP end-to-end tests
//!
//! The server answers a client by unicast to the address it sent from (as
//! long as the client does not ask for a broadcast reply), so the whole
//! DISCOVER → OFFER → REQUEST → ACK exchange works over loopback, without
//! privileges or a separate network. The server is given 127.0.0.1, so it
//! hands out 127.0.0.100 to 127.0.0.199.

use std::net::{Ipv4Addr, UdpSocket};
use std::time::Duration;

use dhcp4r::options::{self, DhcpOption, MessageType};
use dhcp4r::packet::Packet;

use crate::harness::{arg, free_udp_port, Fixture, Server};

const SERVER_IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);

struct Client {
    socket: UdpSocket,
    server_port: u16,
    mac: [u8; 6],
    xid: u32,
}

impl Client {
    fn new(server_port: u16, mac: [u8; 6]) -> Client {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Client { socket, server_port, mac, xid: u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]) }
    }

    fn exchange(&self, options: Vec<DhcpOption>) -> Packet {
        let raw = self.exchange_raw(options);
        let reply = Packet::from(&raw).unwrap_or_else(|_| panic!("invalid DHCP reply"));
        assert!(reply.reply);
        assert_eq!(reply.xid, self.xid);
        assert_eq!(reply.chaddr, self.mac);
        reply
    }

    /// Sends a request and returns the reply as it came, undecoded
    fn exchange_raw(&self, options: Vec<DhcpOption>) -> Vec<u8> {
        let packet = Packet {
            reply: false,
            hops: 0,
            xid: self.xid,
            secs: 0,
            broadcast: false,
            ciaddr: Ipv4Addr::UNSPECIFIED,
            yiaddr: Ipv4Addr::UNSPECIFIED,
            siaddr: Ipv4Addr::UNSPECIFIED,
            giaddr: Ipv4Addr::UNSPECIFIED,
            chaddr: self.mac,
            options,
        };
        let mut buf = [0u8; 1500];
        let encoded = packet.encode(&mut buf);
        self.socket.send_to(encoded, ("127.0.0.1", self.server_port)).unwrap();

        let mut buf = [0u8; 1500];
        let (n, _) = self.socket.recv_from(&mut buf).expect("no answer from the DHCP server");
        buf[..n].to_vec()
    }

    fn discover(&self) -> Packet {
        self.exchange(vec![DhcpOption::DhcpMessageType(MessageType::Discover)])
    }

    fn request(&self, ip: Ipv4Addr) -> Packet {
        self.exchange(vec![
            DhcpOption::DhcpMessageType(MessageType::Request),
            DhcpOption::ServerIdentifier(SERVER_IP),
            DhcpOption::RequestedIpAddress(ip),
        ])
    }

    /// DISCOVER then REQUEST: returns the leased address
    fn lease(&self) -> Ipv4Addr {
        let offer = self.discover();
        assert!(offer.message_type() == Ok(MessageType::Offer), "expected an OFFER");
        let ack = self.request(offer.yiaddr);
        assert!(ack.message_type() == Ok(MessageType::Ack), "expected an ACK");
        assert_eq!(ack.yiaddr, offer.yiaddr);
        ack.yiaddr
    }
}

fn in_pool(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[..3] == [127, 0, 0] && (100..=199).contains(&o[3])
}

fn start() -> (Server, u16, Fixture) {
    let fixture = Fixture::new();
    let port = free_udp_port();
    let server = Server::start(fixture.path(), &[arg("dhcp", port)]);
    (server, port, fixture)
}

#[test]
fn leases_an_address_from_the_servers_subnet() {
    let (mut server, port, _f) = start();
    let client = Client::new(port, [0x02, 0, 0, 0, 0, 0x01]);

    let offer = client.discover();
    assert!(offer.message_type() == Ok(MessageType::Offer));
    assert!(in_pool(offer.yiaddr), "{} is not in the pool", offer.yiaddr);
    assert!(matches!(offer.option(options::SERVER_IDENTIFIER), Some(DhcpOption::ServerIdentifier(ip)) if *ip == SERVER_IP));
    assert!(matches!(offer.option(options::ROUTER), Some(DhcpOption::Router(r)) if r == &vec![SERVER_IP]));
    // dhcp4r does not decode the subnet mask, so it arrives as a raw option
    let mask = match offer.option(options::SUBNET_MASK) {
        Some(DhcpOption::SubnetMask(m)) => m.octets().to_vec(),
        Some(DhcpOption::Unrecognized(raw)) => raw.data.clone(),
        _ => panic!("no subnet mask offered"),
    };
    assert_eq!(mask, vec![255, 255, 255, 0]);

    let ack = client.request(offer.yiaddr);
    assert!(ack.message_type() == Ok(MessageType::Ack));
    assert_eq!(ack.yiaddr, offer.yiaddr);
    assert!(matches!(ack.option(options::IP_ADDRESS_LEASE_TIME), Some(DhcpOption::IpAddressLeaseTime(t)) if *t > 0));

    server.wait_for(&format!("leased {} to 02:00:00:00:00:01", ack.yiaddr), Duration::from_secs(5));
}

#[test]
fn gives_each_client_its_own_address() {
    let (_server, port, _f) = start();

    let a = Client::new(port, [0x02, 0, 0, 0, 0, 0x0a]).lease();
    let b = Client::new(port, [0x02, 0, 0, 0, 0, 0x0b]).lease();
    assert_ne!(a, b);
    assert!(in_pool(a) && in_pool(b));
}

#[test]
fn gives_a_client_back_its_address() {
    let (_server, port, _f) = start();
    let client = Client::new(port, [0x02, 0, 0, 0, 0, 0x0c]);

    let first = client.lease();
    let again = client.discover();
    assert_eq!(again.yiaddr, first);
}

#[test]
fn refuses_addresses_outside_the_pool() {
    let (_server, port, _f) = start();
    let client = Client::new(port, [0x02, 0, 0, 0, 0, 0x0d]);

    let nak = client.request(Ipv4Addr::new(127, 0, 0, 5));
    assert!(nak.message_type() == Ok(MessageType::Nak), "expected a NAK");
}

#[test]
fn refuses_an_address_leased_to_another_client() {
    let (_server, port, _f) = start();

    let taken = Client::new(port, [0x02, 0, 0, 0, 0, 0x0e]).lease();
    let other = Client::new(port, [0x02, 0, 0, 0, 0, 0x0f]);
    assert!(other.request(taken).message_type() == Ok(MessageType::Nak));
}

#[test]
fn needs_a_specific_address() {
    if crate::harness::headless_only() {
        return;
    }
    let fixture = Fixture::new();
    let mut server = Server::spawn(fixture.path(), "0.0.0.0", &[arg("dhcp", free_udp_port())]);
    let status = server.wait_exit(Duration::from_secs(10)).expect("quick-serve should exit");
    assert_eq!(status.code(), Some(1), "{}", server.output());
    assert!(server.output().contains("DHCP needs the IPv4 address"), "{}", server.output());
}

#[test]
fn hands_out_a_custom_range() {
    let fixture = Fixture::new();
    let port = free_udp_port();
    let _server = Server::start(fixture.path(), &[arg("dhcp", port), "--dhcp-range=20-21".into()]);

    let a = Client::new(port, [0x02, 0, 0, 0, 1, 0x01]).lease();
    let b = Client::new(port, [0x02, 0, 0, 0, 1, 0x02]).lease();
    let mut got = [a, b];
    got.sort();
    assert_eq!(got, [Ipv4Addr::new(127, 0, 0, 20), Ipv4Addr::new(127, 0, 0, 21)]);

    // The range is exhausted: no offer for a third client
    let c = Client::new(port, [0x02, 0, 0, 0, 1, 0x03]);
    c.socket.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let mut buf = [0u8; 1500];
    let packet = Packet {
        reply: false, hops: 0, xid: 1, secs: 0, broadcast: false,
        ciaddr: Ipv4Addr::UNSPECIFIED, yiaddr: Ipv4Addr::UNSPECIFIED,
        siaddr: Ipv4Addr::UNSPECIFIED, giaddr: Ipv4Addr::UNSPECIFIED,
        chaddr: c.mac, options: vec![DhcpOption::DhcpMessageType(MessageType::Discover)],
    };
    c.socket.send_to(packet.encode(&mut buf), ("127.0.0.1", port)).unwrap();
    assert!(c.socket.recv_from(&mut buf).is_err(), "expected no offer once the range is used up");
}

#[test]
fn rejects_a_range_outside_the_subnet() {
    if crate::harness::headless_only() {
        return;
    }
    let fixture = Fixture::new();
    let mut server = Server::spawn(fixture.path(), "127.0.0.1", &[arg("dhcp", free_udp_port()), "--dhcp-range=10.0.0.1-10.0.0.9".into()]);
    let status = server.wait_exit(Duration::from_secs(10)).expect("quick-serve should exit");
    assert_eq!(status.code(), Some(1), "{}", server.output());
    assert!(server.output().contains("must be in the subnet"), "{}", server.output());
}

#[test]
fn tells_clients_what_to_boot() {
    let fixture = Fixture::new();
    let port = free_udp_port();
    let mut server = Server::start(fixture.path(), &[arg("dhcp", port), "--boot-file=sub dir/nested file.bin".into()]);
    let client = Client::new(port, [0x02, 0, 0, 0, 0, 0x09]);

    let raw = client.exchange_raw(vec![DhcpOption::DhcpMessageType(MessageType::Discover)]);
    let offer = Packet::from(&raw).unwrap_or_else(|_| panic!("invalid DHCP reply"));
    // BOOTP: the next server, and the file name (NUL-terminated, at 108)
    assert_eq!(offer.siaddr, SERVER_IP);
    let name: &[u8] = b"sub dir/nested file.bin";
    assert_eq!(&raw[108..108 + name.len()], name);
    assert_eq!(raw[108 + name.len()], 0);
    // DHCP options 66 (TFTP server) and 67 (boot file)
    let option = |code: u8| match offer.option(code) {
        Some(DhcpOption::Unrecognized(r)) => r.data.clone(),
        other => panic!("option {} missing: {:?}", code, other.map(|o| o.code())),
    };
    assert_eq!(option(66), b"127.0.0.1");
    assert_eq!(option(67), b"sub dir/nested file.bin");

    server.wait_for("Clients are told to boot sub dir/nested file.bin over TFTP from 127.0.0.1", Duration::from_secs(5));
}

#[test]
fn warns_about_a_missing_boot_file() {
    let fixture = Fixture::new();
    let port = free_udp_port();
    let mut server = Server::start(fixture.path(), &[arg("dhcp", port), "--boot-file=missing.img".into()]);
    server.wait_for("The boot file missing.img is not in", Duration::from_secs(5));
}
