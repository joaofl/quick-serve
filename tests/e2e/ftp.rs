//! FTP end-to-end tests, with a minimal passive-mode client

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::harness::{arg, free_tcp_port, Fixture, Server};

struct Ftp {
    control: BufReader<TcpStream>,
}

impl Ftp {
    /// Connects and logs in anonymously, in binary mode
    fn login(port: u16) -> Ftp {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("cannot connect");
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut ftp = Ftp { control: BufReader::new(stream) };
        ftp.expect(220);
        ftp.command("USER anonymous", 331);
        ftp.command("PASS test@example.com", 230);
        ftp.command("TYPE I", 200);
        ftp
    }

    /// Reads a (possibly multi-line) reply: code and text
    fn reply(&mut self) -> (u16, String) {
        let mut text = String::new();
        let mut line = String::new();
        self.control.read_line(&mut line).expect("no reply");
        text.push_str(&line);
        let code: u16 = line[..3].parse().unwrap_or_else(|_| panic!("bad reply: {:?}", line));
        if line.as_bytes().get(3) == Some(&b'-') {
            // Multi-line: ends with "<code> "
            loop {
                line.clear();
                self.control.read_line(&mut line).expect("unterminated reply");
                text.push_str(&line);
                if line.starts_with(&format!("{} ", code)) {
                    break;
                }
            }
        }
        (code, text)
    }

    fn expect(&mut self, code: u16) -> String {
        let (got, text) = self.reply();
        assert_eq!(got, code, "unexpected FTP reply: {}", text);
        text
    }

    fn send(&mut self, cmd: &str) {
        let stream = self.control.get_mut();
        stream.write_all(cmd.as_bytes()).unwrap();
        stream.write_all(b"\r\n").unwrap();
    }

    fn command(&mut self, cmd: &str, code: u16) -> String {
        self.send(cmd);
        self.expect(code)
    }

    /// Opens a passive data connection
    fn pasv(&mut self) -> TcpStream {
        let text = self.command("PASV", 227);
        // 227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)
        let nums: Vec<u16> = text[text.find('(').unwrap() + 1..text.find(')').unwrap()]
            .split(',')
            .map(|n| n.trim().parse().unwrap())
            .collect();
        let port = nums[4] * 256 + nums[5];
        // The server may announce another address; the tests run locally
        let data = TcpStream::connect(("127.0.0.1", port)).expect("cannot open data connection");
        data.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        data
    }

    fn retr(&mut self, file: &str) -> Result<Vec<u8>, String> {
        let mut data = self.pasv();
        self.send(&format!("RETR {}", file));
        let (code, text) = self.reply();
        if code != 150 && code != 125 {
            return Err(text);
        }
        let mut buf = Vec::new();
        let _ = data.read_to_end(&mut buf);
        // The server may only find out the file is missing after "150"
        match self.reply() {
            (226, _) => Ok(buf),
            (_, text) => Err(text),
        }
    }

    /// Uploads a file; returns the error reply if refused
    fn stor(&mut self, file: &str, content: &[u8]) -> Result<(), String> {
        let mut data = self.pasv();
        self.send(&format!("STOR {}", file));
        let (code, text) = self.reply();
        if code != 150 && code != 125 {
            return Err(text);
        }
        let _ = data.write_all(content);
        drop(data);
        match self.reply() {
            (226, _) => Ok(()),
            (_, text) => Err(text),
        }
    }

    fn list(&mut self) -> String {
        let mut data = self.pasv();
        self.send("LIST");
        let (code, text) = self.reply();
        assert!(code == 150 || code == 125, "LIST refused: {}", text);
        let mut buf = String::new();
        data.read_to_string(&mut buf).unwrap();
        self.expect(226);
        buf
    }
}

fn start(fixture: &Fixture) -> (Server, u16) {
    let port = free_tcp_port();
    (Server::start(fixture.path(), &[arg("ftp", port)]), port)
}

#[test]
fn downloads_a_large_file_intact() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let mut ftp = Ftp::login(port);
    let data = ftp.retr("data.bin").expect("download failed");
    assert!(data == fixture.read("data.bin"), "downloaded file differs");
    ftp.command("QUIT", 221);
}

#[test]
fn downloads_from_subdirectories() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let mut ftp = Ftp::login(port);
    ftp.command("CWD sub dir", 250);
    let data = ftp.retr("nested file.bin").expect("download failed");
    assert_eq!(data, fixture.read("sub dir/nested file.bin"));
}

#[test]
fn lists_files() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let mut ftp = Ftp::login(port);
    let listing = ftp.list();
    for name in ["data.bin", "small.txt", "sub dir"] {
        assert!(listing.contains(name), "{} missing from listing:\n{}", name, listing);
    }
}

#[test]
fn accepts_uploads_when_allowed() {
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let mut server = Server::start(fixture.path(), &[arg("ftp", port), "--upload".into()]);

    let content = crate::harness::test_data(200_000, 42);
    let mut ftp = Ftp::login(port);
    ftp.stor("uploaded.bin", &content).expect("upload refused");
    assert!(fixture.read("uploaded.bin") == content, "uploaded file differs");

    server.wait_for("uploaded /uploaded.bin", Duration::from_secs(5));
}

#[test]
fn reports_missing_files() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let mut ftp = Ftp::login(port);
    let err = ftp.retr("nonexistent.bin").expect_err("download should fail");
    assert!(err.starts_with("550"), "expected 550, got {}", err);
}

#[test]
fn logs_downloads() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture);

    let mut ftp = Ftp::login(port);
    ftp.retr("small.txt").unwrap();
    server.wait_for("downloaded /small.txt", Duration::from_secs(5));
}

#[test]
fn refuses_writes_by_default() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture);

    let mut ftp = Ftp::login(port);
    let err = ftp.stor("uploaded.bin", b"data").expect_err("upload should be refused");
    assert!(err.starts_with("550"), "expected 550, got {}", err);
    assert!(!fixture.path().join("uploaded.bin").exists());

    ftp.send("DELE small.txt");
    assert_eq!(ftp.reply().0, 550);
    ftp.send("MKD newdir");
    assert_eq!(ftp.reply().0, 550);
    assert!(fixture.path().join("small.txt").exists());
    assert!(!fixture.path().join("newdir").exists());

    server.wait_for("uploads are not allowed", Duration::from_secs(5));
}

#[test]
fn asks_for_a_login_when_set() {
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let mut server = Server::start(fixture.path(), &[arg("ftp", port), "--auth=board:secret".into()]);

    let connect = || {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut ftp = Ftp { control: BufReader::new(stream) };
        ftp.expect(220);
        ftp
    };

    let mut ftp = connect();
    ftp.command("USER anonymous", 331);
    ftp.send("PASS guest");
    assert_eq!(ftp.reply().0, 530, "anonymous is refused");
    server.wait_for("failed to log in as anonymous", Duration::from_secs(5));

    let mut ftp = connect();
    ftp.command("USER board", 331);
    ftp.command("PASS secret", 230);
    ftp.command("TYPE I", 200);
    assert_eq!(ftp.retr("small.txt").unwrap(), b"hello from quick-serve\n");
}
