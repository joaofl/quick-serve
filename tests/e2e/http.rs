//! HTTP end-to-end tests, with a minimal HTTP/1.1 client

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::harness::{arg, free_tcp_port, Fixture, Server};

struct Response {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Sends a request and reads the whole response. The path is sent as is,
/// so tests can send paths a normal client would clean up (`/../`).
fn request(port: u16, method: &str, path: &str, extra_headers: &[&str]) -> Response {
    request_with_body(port, method, path, extra_headers, &[])
}

fn request_with_body(port: u16, method: &str, path: &str, extra_headers: &[&str], body: &[u8]) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("cannot connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n", method, path);
    for h in extra_headers {
        req.push_str(h);
        req.push_str("\r\n");
    }
    if !body.is_empty() || method == "PUT" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("cannot read response");

    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("no end of headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();

    let mut lines = head.lines();
    let status = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();

    let body = if headers.get("transfer-encoding").is_some_and(|v: &String| v.contains("chunked")) { dechunk(&body) } else { body };
    Response { status, headers, body }
}

/// Decodes a chunked body
fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let line_end = raw.windows(2).position(|w| w == b"\r\n").expect("no chunk size");
        let size = usize::from_str_radix(std::str::from_utf8(&raw[..line_end]).unwrap().split(';').next().unwrap().trim(), 16).unwrap();
        raw = &raw[line_end + 2..];
        if size == 0 {
            return body;
        }
        body.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

fn get(port: u16, path: &str) -> Response {
    request(port, "GET", path, &[])
}

fn start(fixture: &Fixture) -> (Server, u16) {
    let port = free_tcp_port();
    (Server::start(fixture.path(), &[arg("http", port)]), port)
}

fn start_with_uploads(fixture: &Fixture) -> (Server, u16) {
    let port = free_tcp_port();
    (Server::start(fixture.path(), &[arg("http", port), "--upload".into()]), port)
}

fn put(port: u16, path: &str, body: &[u8]) -> Response {
    request_with_body(port, "PUT", path, &[], body)
}

#[test]
fn downloads_a_large_file_intact() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let r = get(port, "/data.bin");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-length"), Some(fixture.read("data.bin").len().to_string().as_str()));
    assert_eq!(r.header("content-type"), Some("application/octet-stream"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert!(r.header("last-modified").is_some());
    assert!(r.body == fixture.read("data.bin"), "downloaded file differs");
}

#[test]
fn guesses_the_content_type() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let r = get(port, "/small.txt");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.text(), "hello from quick-serve\n");
}

#[test]
fn serves_concurrent_downloads() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);
    let expected = fixture.read("data.bin");

    let handles: Vec<_> = (0..6).map(|_| std::thread::spawn(move || get(port, "/data.bin"))).collect();
    for h in handles {
        let r = h.join().unwrap();
        assert_eq!(r.status, 200);
        assert!(r.body == expected, "a concurrent download differs");
    }
}

#[test]
fn answers_range_requests() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);
    let data = fixture.read("data.bin");
    let len = data.len();

    let r = request(port, "GET", "/data.bin", &["Range: bytes=100-199"]);
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some(format!("bytes 100-199/{}", len).as_str()));
    assert_eq!(r.body, data[100..200]);

    // Resuming a download: from an offset to the end
    let r = request(port, "GET", "/data.bin", &["Range: bytes=1000000-"]);
    assert_eq!(r.status, 206);
    assert!(r.body == data[1_000_000..]);

    // The last bytes
    let r = request(port, "GET", "/data.bin", &["Range: bytes=-10"]);
    assert_eq!(r.status, 206);
    assert_eq!(r.body, data[len - 10..]);

    let r = request(port, "GET", "/data.bin", &[&format!("Range: bytes={}-", len)]);
    assert_eq!(r.status, 416);
    assert_eq!(r.header("content-range"), Some(format!("bytes */{}", len).as_str()));
}

#[test]
fn answers_requests_for_several_ranges() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);
    let data = fixture.read("data.bin");
    let len = data.len();

    // As download managers and PDF readers ask: parts in one answer
    let r = request(port, "GET", "/data.bin", &["Range: bytes=500-599, 0-9, -5"]);
    assert_eq!(r.status, 206);
    let content_type = r.header("content-type").unwrap().to_string();
    let boundary = content_type.strip_prefix("multipart/byteranges; boundary=").expect(&content_type);
    assert_eq!(r.header("content-length"), Some(r.body.len().to_string().as_str()));

    let mut expected = Vec::new();
    for (start, end) in [(0, 9), (500, 599), (len - 5, len - 1)] {
        expected.extend_from_slice(
            format!("\r\n--{}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {}-{}/{}\r\n\r\n", boundary, start, end, len).as_bytes(),
        );
        expected.extend_from_slice(&data[start..=end]);
    }
    expected.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
    assert!(r.body == expected, "the parts differ");

    // Ranges that overlap are merged into one
    let r = request(port, "GET", "/data.bin", &["Range: bytes=0-99,50-199"]);
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some(format!("bytes 0-199/{}", len).as_str()));
    assert_eq!(r.body, data[..200]);
}

#[test]
fn head_returns_headers_only() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let r = request(port, "HEAD", "/data.bin", &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-length"), Some(fixture.read("data.bin").len().to_string().as_str()));
    assert!(r.body.is_empty());
}

#[test]
fn lists_directories() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let r = get(port, "/");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    let html = r.text();
    assert!(html.contains("href=\"data.bin\""), "{}", html);
    assert!(html.contains("href=\"sub%20dir/\""), "{}", html);
    assert!(!html.contains("href=\"../\""), "the root has no parent link");

    // Directories get a trailing slash, so relative links work
    let r = get(port, "/sub%20dir");
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("/sub%20dir/"));

    let r = get(port, "/sub%20dir/");
    assert_eq!(r.status, 200);
    assert!(r.text().contains("href=\"nested%20file.bin\""));
    assert!(r.text().contains("href=\"../\""));

    // Encoded names are decoded
    let r = get(port, "/sub%20dir/nested%20file.bin");
    assert_eq!(r.status, 200);
    assert!(r.body == fixture.read("sub dir/nested file.bin"));
}

#[test]
fn serves_index_html_instead_of_a_listing() {
    let fixture = Fixture::new();
    fixture.write("index.html", b"<h1>home</h1>");
    let (_server, port) = start(&fixture);

    let r = get(port, "/");
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "<h1>home</h1>");
}

#[test]
fn rejects_bad_requests() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    assert_eq!(get(port, "/nonexistent.bin").status, 404);
    assert_eq!(get(port, "/../../etc/passwd").status, 400);
    assert_eq!(get(port, "/%2e%2e/%2e%2e/etc/passwd").status, 400);
    assert_eq!(get(port, "/bad%zz").status, 400);

    let r = request(port, "DELETE", "/data.bin", &[]);
    assert_eq!(r.status, 405);
    assert_eq!(r.header("allow"), Some("GET, HEAD, OPTIONS, PROPFIND"));
    assert!(fixture.path().join("data.bin").exists());
    assert_eq!(request(port, "PATCH", "/data.bin", &[]).status, 405);
}

#[test]
fn logs_requests() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture);

    get(port, "/small.txt");
    get(port, "/missing");
    server.wait_for("\"GET /missing\" 404", Duration::from_secs(5));
    assert!(server.output().contains("127.0.0.1 \"GET /small.txt\" 200"), "{}", server.output());
}

#[test]
fn refuses_uploads_by_default() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    let r = put(port, "/new.bin", b"data");
    assert_eq!(r.status, 405);
    assert_eq!(r.header("allow"), Some("GET, HEAD, OPTIONS, PROPFIND"));
    assert!(!fixture.path().join("new.bin").exists());
    // No upload button either
    assert!(!get(port, "/").text().contains("Upload files"));
}

#[test]
fn accepts_uploads_when_allowed() {
    let fixture = Fixture::new();
    let (mut server, port) = start_with_uploads(&fixture);
    let content = crate::harness::test_data(2 * 1024 * 1024 + 7, 9);

    let r = put(port, "/sub%20dir/new%20file.bin", &content);
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(fixture.read("sub dir/new file.bin") == content, "uploaded file differs");
    server.wait_for("uploaded /sub dir/new file.bin (2.0 MiB)", Duration::from_secs(5));

    // Uploading again replaces the file
    let r = put(port, "/sub%20dir/new%20file.bin", b"short");
    assert_eq!(r.status, 200);
    assert_eq!(fixture.read("sub dir/new file.bin"), b"short");

    // No temporary file is left behind
    let names: Vec<String> = std::fs::read_dir(fixture.path().join("sub dir")).unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.ends_with(".part")), "{:?}", names);

    // The listing offers an upload button
    let html = get(port, "/").text();
    assert!(html.contains("Upload files"), "{}", html);
    let allow = request(port, "PATCH", "/data.bin", &[]).header("allow").unwrap_or_default().to_string();
    assert!(allow.starts_with("GET, HEAD, PUT,") && allow.contains("DELETE"), "{}", allow);
}

#[test]
fn rejects_bad_uploads() {
    let fixture = Fixture::new();
    let (_server, port) = start_with_uploads(&fixture);

    assert_eq!(put(port, "/", b"x").status, 400, "a folder is not a file name");
    assert_eq!(put(port, "/sub%20dir", b"x").status, 409, "a folder has that name");
    assert_eq!(put(port, "/missing/file.bin", b"x").status, 409, "the folder does not exist");
    assert_eq!(put(port, "/../escape.bin", b"x").status, 400);
    assert!(!fixture.path().parent().unwrap().join("escape.bin").exists());
}

#[test]
fn asks_for_a_login_when_set() {
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let mut server = Server::start(fixture.path(), &[arg("http", port), "--auth=board:secret".into()]);
    server.wait_for("login as board", Duration::from_secs(5));

    let r = get(port, "/small.txt");
    assert_eq!(r.status, 401);
    assert_eq!(r.header("www-authenticate"), Some("Basic realm=\"quick-serve\", charset=\"UTF-8\""));
    assert!(!r.text().contains("hello"));

    // board:wrong
    assert_eq!(request(port, "GET", "/small.txt", &["Authorization: Basic Ym9hcmQ6d3Jvbmc="]).status, 401);
    // board:secret
    let r = request(port, "GET", "/small.txt", &["Authorization: Basic Ym9hcmQ6c2VjcmV0"]);
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "hello from quick-serve\n");
}

#[test]
fn rejects_a_malformed_login() {
    if crate::harness::headless_only() {
        return;
    }
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let mut server = Server::spawn(fixture.path(), "127.0.0.1", &[arg("http", port), "--auth=nopassword".into()]);
    let status = server.wait_exit(Duration::from_secs(10)).expect("should exit");
    assert!(!status.success());
    assert!(server.output().contains("USER:PASSWORD"), "{}", server.output());
}

#[test]
fn downloads_a_folder_as_zip() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture);

    // The listing offers it
    assert!(get(port, "/").text().contains("href=\"?zip\""));

    let r = get(port, "/?zip");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("application/zip"));
    let disposition = r.header("content-disposition").unwrap().to_string();
    assert!(disposition.starts_with("attachment; filename=\"") && disposition.ends_with(".zip\""), "{}", disposition);

    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(r.body)).expect("not a zip");
    let mut names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["data.bin", "exact.bin", "small.txt", "sub dir/", "sub dir/nested file.bin"]);
    for name in ["data.bin", "sub dir/nested file.bin"] {
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut zip.by_name(name).unwrap(), &mut content).unwrap();
        assert!(content == fixture.read(name), "{} differs in the zip", name);
    }
    server.wait_for("downloaded / as ", Duration::from_secs(5));

    // A subfolder, named after it
    let r = get(port, "/sub%20dir/?zip");
    assert_eq!(r.header("content-disposition"), Some("attachment; filename=\"sub dir.zip\""));
    let zip = zip::ZipArchive::new(std::io::Cursor::new(r.body)).unwrap();
    let names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
    assert_eq!(names, ["nested file.bin"]);
}

////////////////////////////////////////////////////////////////////////
// WebDAV: the same server, mounted as a drive
////////////////////////////////////////////////////////////////////////

const PROPFIND: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?><propfind xmlns="DAV:"><allprop/></propfind>"#;

#[test]
fn webdav_clients_can_browse() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    // How file managers find out they can mount it
    let r = request(port, "OPTIONS", "/", &[]);
    assert_eq!(r.status, 200);
    assert!(r.header("dav").is_some_and(|d| d.contains('1')), "{:?}", r.headers);

    let r = request_with_body(port, "PROPFIND", "/", &["Depth: 1", "Content-Type: application/xml"], PROPFIND);
    assert_eq!(r.status, 207, "{}", r.text());
    let listing = r.text();
    for name in ["small.txt", "data.bin", "sub%20dir/"] {
        assert!(listing.contains(name), "{} is not listed:\n{}", name, listing);
    }
    assert!(listing.contains(&format!("<D:getcontentlength>{}</D:getcontentlength>", fixture.read("data.bin").len())), "{}", listing);

    // Files are still fetched with GET
    assert_eq!(get(port, "/sub%20dir/nested%20file.bin").body, fixture.read("sub dir/nested file.bin"));
}

#[test]
fn webdav_is_read_only_by_default() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture);

    for (method, path, headers) in [
        ("MKCOL", "/new/", vec![]),
        ("DELETE", "/small.txt", vec![]),
        ("MOVE", "/small.txt", vec!["Destination: /moved.txt"]),
    ] {
        let r = request(port, method, path, &headers);
        assert_eq!(r.status, 405, "{} {}", method, path);
    }
    assert!(fixture.path().join("small.txt").exists());
    assert!(!fixture.path().join("new").exists());
}

#[test]
fn webdav_clients_can_change_the_folder_when_allowed() {
    let fixture = Fixture::new();
    let (_server, port) = start_with_uploads(&fixture);

    assert_eq!(request(port, "MKCOL", "/logs/", &[]).status, 201);
    assert_eq!(put(port, "/logs/boot.log", b"booted\n").status, 201);
    let r = request(port, "COPY", "/logs/boot.log", &["Destination: http://127.0.0.1/logs/copy.log"]);
    assert_eq!(r.status, 201, "{}", r.text());
    let r = request(port, "MOVE", "/small.txt", &["Destination: /logs/moved.txt"]);
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(request(port, "DELETE", "/data.bin", &[]).status, 204);

    // Clients that lock before writing (macOS, Windows) get a lock
    let lock = br#"<?xml version="1.0"?><lockinfo xmlns="DAV:"><lockscope><exclusive/></lockscope><locktype><write/></locktype></lockinfo>"#;
    let r = request_with_body(port, "LOCK", "/logs/boot.log", &["Content-Type: application/xml", "Timeout: Second-60"], lock);
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(r.header("lock-token").is_some());

    assert_eq!(fixture.read("logs/boot.log"), b"booted\n");
    assert_eq!(fixture.read("logs/copy.log"), b"booted\n");
    assert_eq!(fixture.read("logs/moved.txt"), b"hello from quick-serve\n");
    assert!(!fixture.path().join("small.txt").exists());
    assert!(!fixture.path().join("data.bin").exists());

    // Nothing goes outside the folder
    let r = request(port, "MOVE", "/logs/boot.log", &["Destination: /../escaped.log"]);
    assert_eq!(r.status, 400);
    assert!(fixture.path().join("logs/boot.log").exists());
}

#[test]
fn webdav_asks_for_the_login() {
    let fixture = Fixture::new();
    let port = free_tcp_port();
    let _server = Server::start(fixture.path(), &[arg("http", port), "--auth=board:s3cret".into()]);

    let r = request_with_body(port, "PROPFIND", "/", &["Depth: 1"], PROPFIND);
    assert_eq!(r.status, 401);
    // board:s3cret
    let r = request_with_body(port, "PROPFIND", "/", &["Depth: 1", "Authorization: Basic Ym9hcmQ6czNjcmV0"], PROPFIND);
    assert_eq!(r.status, 207);
}
