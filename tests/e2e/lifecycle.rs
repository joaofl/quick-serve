//! Whole-process behaviour: several servers at once, exit conditions, errors

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::harness::{arg, free_tcp_port, free_udp_port, Fixture, Server};

fn http_get(port: u16, path: &str) -> Vec<u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", path).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    raw[split + 4..].to_vec()
}

#[test]
fn runs_all_servers_at_once() {
    let fixture = Fixture::new();
    let (http, ftp, tftp, dhcp) = (free_tcp_port(), free_tcp_port(), free_udp_port(), free_udp_port());
    let mut server = Server::start(fixture.path(), &[arg("http", http), arg("ftp", ftp), arg("tftp", tftp), arg("dhcp", dhcp)]);

    for name in ["HTTP", "FTP", "TFTP", "DHCP"] {
        server.wait_for(&format!("{} available at", name), Duration::from_secs(5));
    }

    // Starting the others did not stop any of them
    std::thread::sleep(Duration::from_millis(300));
    assert!(http_get(http, "/small.txt") == fixture.read("small.txt"));
    assert!(TcpStream::connect(("127.0.0.1", ftp)).is_ok(), "FTP is not listening");
    assert!(!server.output().contains("server stopped"), "{}", server.output());
}

#[test]
fn prints_the_reachable_urls() {
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let mut server = Server::spawn(fixture.path(), "0.0.0.0", &[arg("http", port)]);
    // Bound to all interfaces: one URL per interface, loopback included
    server.wait_for(&format!("HTTP available at http://127.0.0.1:{}/", port), Duration::from_secs(10));
}

#[test]
fn exits_after_max_transfers() {
    if crate::harness::headless_only() {
        return;
    }
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let mut server = Server::start(fixture.path(), &[arg("http", port), "--max-transfers=2".into()]);

    http_get(port, "/small.txt");
    assert!(server.wait_exit(Duration::from_millis(500)).is_none(), "exited after a single transfer");
    http_get(port, "/data.bin");

    let status = server.wait_exit(Duration::from_secs(10)).expect("quick-serve did not exit");
    assert!(status.success(), "{}", server.output());
    let out = server.output();
    assert!(out.contains("2 files transferred"), "{}", out);
    assert!(out.contains("Summary HTTP: 2 requests, 2 files"), "{}", out);
}

#[test]
fn exits_after_the_timeout() {
    if crate::harness::headless_only() {
        return;
    }
    let fixture = Fixture::new();
    let started = Instant::now();
    let mut server = Server::start(fixture.path(), &[arg("tftp", free_udp_port()), "--timeout=1".into()]);

    let status = server.wait_exit(Duration::from_secs(10)).expect("quick-serve did not exit");
    assert!(status.success(), "{}", server.output());
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(server.output().contains("Timeout of 1s reached"), "{}", server.output());
}

#[test]
fn fails_when_the_port_is_in_use() {
    if crate::harness::headless_only() {
        return;
    }
    let fixture = Fixture::new();
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = blocker.local_addr().unwrap().port();

    let mut server = Server::spawn(fixture.path(), "127.0.0.1", &[arg("http", port)]);
    let status = server.wait_exit(Duration::from_secs(10)).expect("quick-serve should exit");
    assert_eq!(status.code(), Some(1), "{}", server.output());
    assert!(server.output().contains("HTTP cannot bind"), "{}", server.output());
}

#[test]
fn fails_when_the_folder_does_not_exist() {
    if crate::harness::headless_only() {
        return;
    }
    let mut server = Server::spawn(std::path::Path::new("/does/not/exist"), "127.0.0.1", &[arg("http", free_tcp_port())]);
    let status = server.wait_exit(Duration::from_secs(10)).expect("quick-serve should exit");
    assert_eq!(status.code(), Some(1), "{}", server.output());
    assert!(server.output().contains("Path does not exist"), "{}", server.output());
}
