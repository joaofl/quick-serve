//! TFTP end-to-end tests, with a minimal RFC 1350 client

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use crate::harness::{arg, free_udp_port, Fixture, Server};

const OP_RRQ: u16 = 1;
const OP_WRQ: u16 = 2;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;

#[derive(Debug)]
#[allow(dead_code)] // the fields are read through Debug, in failure messages
enum TftpError {
    /// An ERROR packet from the server: code and message
    Server(u16, String),
    Io(std::io::Error),
}

fn request_packet(op: u16, file: &str) -> Vec<u8> {
    let mut p = op.to_be_bytes().to_vec();
    p.extend_from_slice(file.as_bytes());
    p.push(0);
    p.extend_from_slice(b"octet");
    p.push(0);
    p
}

fn error_of(packet: &[u8]) -> TftpError {
    let code = u16::from_be_bytes([packet[2], packet[3]]);
    let msg = String::from_utf8_lossy(&packet[4..]).trim_end_matches('\0').to_string();
    TftpError::Server(code, msg)
}

/// Downloads a file with 512-byte blocks
fn tftp_get(port: u16, file: &str) -> Result<Vec<u8>, TftpError> {
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(TftpError::Io)?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    socket.send_to(&request_packet(OP_RRQ, file), ("127.0.0.1", port)).map_err(TftpError::Io)?;

    let mut data = Vec::new();
    let mut expected_block: u16 = 1;
    // The server answers from a new port: the transfer ID
    let mut peer: Option<SocketAddr> = None;
    let mut buf = [0u8; 4 + 512];

    loop {
        let (n, from) = socket.recv_from(&mut buf).map_err(TftpError::Io)?;
        if *peer.get_or_insert(from) != from {
            continue; // not from our transfer
        }
        let packet = &buf[..n];
        match u16::from_be_bytes([packet[0], packet[1]]) {
            OP_DATA => {
                let block = u16::from_be_bytes([packet[2], packet[3]]);
                if block == expected_block {
                    data.extend_from_slice(&packet[4..]);
                    expected_block = expected_block.wrapping_add(1);
                }
                let mut ack = OP_ACK.to_be_bytes().to_vec();
                ack.extend_from_slice(&block.to_be_bytes());
                socket.send_to(&ack, from).map_err(TftpError::Io)?;
                // A short block ends the transfer
                if block == expected_block.wrapping_sub(1) && n - 4 < 512 {
                    return Ok(data);
                }
            }
            OP_ERROR => return Err(error_of(packet)),
            op => panic!("unexpected TFTP opcode {}", op),
        }
    }
}

/// Uploads a file with 512-byte blocks
fn tftp_put(port: u16, file: &str, content: &[u8]) -> Result<(), TftpError> {
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(TftpError::Io)?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    socket.send_to(&request_packet(OP_WRQ, file), ("127.0.0.1", port)).map_err(TftpError::Io)?;

    let mut buf = [0u8; 516];
    let mut peer: Option<SocketAddr> = None;
    let mut wait_ack = |expected: u16| -> Result<SocketAddr, TftpError> {
        loop {
            let (n, from) = socket.recv_from(&mut buf).map_err(TftpError::Io)?;
            if *peer.get_or_insert(from) != from {
                continue;
            }
            match u16::from_be_bytes([buf[0], buf[1]]) {
                OP_ACK if u16::from_be_bytes([buf[2], buf[3]]) == expected => return Ok(from),
                OP_ACK => continue,
                OP_ERROR => return Err(error_of(&buf[..n])),
                op => panic!("unexpected TFTP opcode {}", op),
            }
        }
    };

    // ACK 0 accepts the request
    let server = wait_ack(0)?;
    // A last block shorter than 512 bytes (possibly empty) ends the transfer
    let mut chunks: Vec<&[u8]> = content.chunks(512).collect();
    if content.len().is_multiple_of(512) {
        chunks.push(&[]);
    }
    for (i, chunk) in chunks.iter().enumerate() {
        let block = (i + 1) as u16;
        let mut packet = OP_DATA.to_be_bytes().to_vec();
        packet.extend_from_slice(&block.to_be_bytes());
        packet.extend_from_slice(chunk);
        socket.send_to(&packet, server).map_err(TftpError::Io)?;
        wait_ack(block)?;
    }
    Ok(())
}

fn start(fixture: &Fixture) -> (Server, u16) {
    let port = free_udp_port();
    (Server::start(fixture.path(), &[arg("tftp", port)]), port)
}

#[test]
fn downloads_a_large_file_intact() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    // More than 65535 blocks would wrap the block number; 3 MiB is ~6000
    let data = tftp_get(port, "data.bin").expect("download failed");
    assert!(data == fixture.read("data.bin"), "downloaded file differs");
}

#[test]
fn downloads_a_file_that_is_a_multiple_of_the_block_size() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    // Ends with an empty DATA block
    let data = tftp_get(port, "exact.bin").expect("download failed");
    assert_eq!(data, fixture.read("exact.bin"));
}

#[test]
fn downloads_from_subdirectories() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let data = tftp_get(port, "sub dir/nested file.bin").expect("download failed");
    assert_eq!(data, fixture.read("sub dir/nested file.bin"));
}

#[test]
fn reports_missing_files() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    match tftp_get(port, "nonexistent.bin") {
        Err(TftpError::Server(code, _)) => assert_eq!(code, 1, "expected 'file not found'"),
        other => panic!("expected a TFTP error, got {:?}", other.map(|d| d.len())),
    }
}

#[test]
fn does_not_serve_outside_the_folder() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    assert!(matches!(tftp_get(port, "../../../../etc/passwd"), Err(TftpError::Server(..))));
}

#[test]
fn refuses_uploads() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    socket.send_to(&request_packet(OP_WRQ, "upload.bin"), ("127.0.0.1", port)).unwrap();
    let mut buf = [0u8; 516];
    let (n, _) = socket.recv_from(&mut buf).expect("no answer to WRQ");
    assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_ERROR, "{:?}", &buf[..n]);
    assert!(!fixture.path().join("upload.bin").exists());
}

#[test]
fn logs_transfers() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture);

    tftp_get(port, "small.txt").unwrap();
    server.wait_for("finished small.txt", Duration::from_secs(5));
    assert!(server.output().contains("RRQ small.txt"), "{}", server.output());
}

#[test]
fn accepts_uploads_when_allowed() {
    let fixture = Fixture::new();
    let port = free_udp_port();
    let mut server = Server::start(fixture.path(), &[arg("tftp", port), "--upload".into()]);

    let content = crate::harness::test_data(100_000, 5);
    tftp_put(port, "uploaded.bin", &content).expect("upload failed");
    server.wait_for("uploaded uploaded.bin", Duration::from_secs(5));
    assert!(fixture.read("uploaded.bin") == content, "uploaded file differs");
}

const OP_OACK: u16 = 6;

/// Downloads a file asking for the given block size and window size (RFC 2348,
/// RFC 7440) and the transfer size (RFC 2349): returns the data, the options
/// the server accepted, and the largest block received
fn tftp_get_with_options(port: u16, file: &str, blksize: usize, windowsize: u16) -> (Vec<u8>, Vec<(String, String)>, usize) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut rrq = request_packet(OP_RRQ, file);
    for (name, value) in [("blksize", blksize.to_string()), ("windowsize", windowsize.to_string()), ("tsize", "0".to_string())] {
        rrq.extend_from_slice(name.as_bytes());
        rrq.push(0);
        rrq.extend_from_slice(value.as_bytes());
        rrq.push(0);
    }
    socket.send_to(&rrq, ("127.0.0.1", port)).unwrap();

    let mut buf = vec![0u8; 4 + blksize];
    // The server first acknowledges the options
    let (n, server) = socket.recv_from(&mut buf).unwrap();
    assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_OACK, "expected an OACK, got {:?}", &buf[..n.min(20)]);
    let fields: Vec<String> = buf[2..n].split(|b| *b == 0).filter(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    let accepted: Vec<(String, String)> = fields.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect();
    let ack = |block: u16| {
        let mut p = OP_ACK.to_be_bytes().to_vec();
        p.extend_from_slice(&block.to_be_bytes());
        socket.send_to(&p, server).unwrap();
    };
    ack(0);
    // The server may offer smaller blocks than asked for
    let blksize: usize = accepted.iter().find(|(n, _)| n == "blksize").map_or(blksize, |(_, v)| v.parse().unwrap());

    let mut data = Vec::new();
    let mut expected: u16 = 1;
    let mut largest = 0;
    loop {
        let (n, from) = socket.recv_from(&mut buf).unwrap();
        assert_eq!(from, server);
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_DATA);
        let block = u16::from_be_bytes([buf[2], buf[3]]);
        if block != expected {
            // Out of order: ask for the window again from the last good block
            ack(expected.wrapping_sub(1));
            continue;
        }
        data.extend_from_slice(&buf[4..n]);
        largest = largest.max(n - 4);
        expected = expected.wrapping_add(1);
        let last = n - 4 < blksize;
        // Acknowledge each full window, and the end
        if last || block.is_multiple_of(windowsize) {
            ack(block);
        }
        if last {
            return (data, accepted, largest);
        }
    }
}

#[test]
fn negotiates_bigger_blocks_and_windows() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);
    let expected = fixture.read("data.bin");

    let (data, accepted, largest) = tftp_get_with_options(port, "data.bin", 1468, 16);
    assert!(data == expected, "downloaded file differs");
    let get = |name: &str| accepted.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    assert_eq!(get("blksize"), Some("1468"));
    assert_eq!(get("windowsize"), Some("16"));
    assert_eq!(get("tsize"), Some(expected.len().to_string().as_str()), "the server tells the size");
    assert_eq!(largest, 1468, "the blocks have the negotiated size");
}

#[test]
fn serves_large_blocks() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    // The largest block size TFTP allows; on loopback, no fragmentation issue.
    // macOS cannot send datagrams that big: the server offers less
    let (data, accepted, largest) = tftp_get_with_options(port, "data.bin", 65464, 4);
    assert!(data == fixture.read("data.bin"), "downloaded file differs");
    let offered = if cfg!(target_os = "macos") { 8192 } else { 65464 };
    assert!(accepted.contains(&("blksize".to_string(), offered.to_string())), "{:?}", accepted);
    assert_eq!(largest, offered);
}
