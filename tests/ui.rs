//! UI tests: the app's UI code runs in a simulated window (egui_kittest),
//! in memory, and is driven like a user would, through its accessibility
//! tree, with the real servers behind it.
//!
//! No OS window opens: window creation, the OS folder dialog, the clipboard
//! and the GPU are not covered.
#![cfg(feature = "ui")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use clap::Parser;
use egui::{Key, Modifiers};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use log::LevelFilter;

use quick_serve::ui::window::UI;
use quick_serve::utils::logger::{LogBuffer, MyLogger};
use quick_serve::stats::stats;
use quick_serve::{server_starter_receiver, Protocol, PROTOCOL_LIST, stop_all, wait_until_stopped, Cli, CommandMsg, DefaultChannel};

/// The servers' state is global, so the tests take turns
static SERIAL: Mutex<()> = Mutex::new(());

/// The log buffer of the global logger, shared by all tests
fn logs() -> LogBuffer {
    static LOGS: OnceLock<LogBuffer> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logger = MyLogger::new(LevelFilter::Info, true);
        let logs = logger.logs.clone().unwrap();
        log::set_boxed_logger(Box::new(logger)).unwrap();
        log::set_max_level(LevelFilter::Info);
        logs
    })
    .clone()
}

struct App {
    harness: Harness<'static, UI>,
    sender: tokio::sync::broadcast::Sender<CommandMsg>,
    dir: tempfile::TempDir,
    // Dropped last: the servers run on it
    _runtime: tokio::runtime::Runtime,
    _serial: MutexGuard<'static, ()>,
}

impl App {
    /// Opens the window as `quick-serve-gui <args>`, serving a new folder
    /// with `small.txt` in it
    fn open(args: &[&str]) -> App {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.txt"), b"hello from quick-serve\n").unwrap();
        App::open_in(dir, args, [1100.0, 800.0], 1.0)
    }

    /// Opens a window of `size` points serving `dir`
    fn open_in(dir: tempfile::TempDir, args: &[&str], size: [f32; 2], pixels_per_point: f32) -> App {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let logs = logs();
        logs.lock().unwrap().clear();
        // A fresh start: the counters are global too
        for p in PROTOCOL_LIST {
            stats(p).reset_counters();
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let channel: DefaultChannel<CommandMsg> = Default::default();
        {
            let _guard = runtime.enter();
            server_starter_receiver(&channel);
        }

        let mut argv = vec!["quick-serve-gui".to_string(), format!("--serve-dir={}", dir.path().display())];
        argv.extend(args.iter().map(|a| a.to_string()));
        let cli = Cli::parse_from(argv);

        let sender = channel.sender.clone();
        let ui_sender = sender.clone();
        let mut harness = Harness::builder()
            .with_size(size)
            .with_pixels_per_point(pixels_per_point)
            .build_eframe(move |cc| UI::new(cc, ui_sender, logs, &cli));
        harness.step();

        App { harness, sender, dir, _runtime: runtime, _serial: serial }
    }

    fn step(&mut self) {
        self.harness.step();
    }

    /// Steps the UI until `label` (or a label containing it) is shown
    fn wait_for(&mut self, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            self.step();
            if self.shows(label) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("{:?} was not shown within 10s", label);
    }

    /// Whether a widget whose label contains `label` is shown
    fn shows(&self, label: &str) -> bool {
        self.harness.query_all_by_label_contains(label).next().is_some()
    }

    fn click(&mut self, label: &str) {
        self.harness.get_by_label(label).click();
        self.step();
        self.step();
    }

    fn is_on(&self, switch: &str) -> bool {
        self.harness.get_by_label(switch).accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)
    }

    fn is_enabled(&self, label: &str) -> bool {
        !self.harness.get_by_label(label).accesskit_node().is_disabled()
    }

    /// Replaces the text of the field labelled `label`
    fn type_into(&mut self, label: &str, text: &str) {
        self.harness.get_by_label(label).click();
        self.step();
        self.harness.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
        self.step();
        self.harness.get_by_label(label).type_text(text);
        self.step();
        self.harness.key_press(Key::Enter);
        self.step();
    }

    fn set_port(&mut self, protocol: &str, port: u16) {
        self.harness.get_by_label(&format!("{} port", protocol)).set_value_accesskit(port as f64);
        self.step();
        self.step();
    }
}

impl Drop for App {
    fn drop(&mut self) {
        stop_all(&self.sender);
        wait_until_stopped(Duration::from_secs(5));
    }
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn http(port: u16, method: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "{} {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", method, path, body.len()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status = String::from_utf8_lossy(&raw[9..12]).parse().unwrap();
    (status, raw[split + 4..].to_vec())
}

#[test]
fn switching_http_on_serves_the_folder() {
    let mut app = App::open(&[]);
    let port = free_tcp_port();
    app.set_port("HTTP", port);

    assert!(!app.is_on("HTTP server"));
    app.click("HTTP server");
    app.wait_for("HTTP status: Running");
    assert!(app.is_on("HTTP server"));

    let (status, body) = http(port, "GET", "/small.txt", b"");
    assert_eq!(status, 200);
    assert_eq!(body, b"hello from quick-serve\n");

    // The request shows in the card's counters and in the log
    app.wait_for("1 requests · 1 files");
    app.wait_for("\"GET /small.txt\" 200");

    app.click("HTTP server");
    app.wait_for("HTTP status: Stopped");
    assert!(!app.is_on("HTTP server"));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "the port is still open");
}

#[test]
fn settings_are_locked_while_serving() {
    let mut app = App::open(&[]);
    app.set_port("TFTP", free_tcp_port());

    assert!(app.is_enabled("Folder"));
    assert!(app.is_enabled("TFTP port"));
    app.click("TFTP server");
    app.wait_for("TFTP status: Running");

    assert!(!app.is_enabled("Folder"));
    assert!(!app.is_enabled("Address"));
    assert!(!app.is_enabled("TFTP port"));
    // Other servers can still change their port
    assert!(app.is_enabled("HTTP port"));
}

#[test]
fn a_failure_switches_the_server_off_and_says_why() {
    let mut app = App::open(&[]);
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = blocker.local_addr().unwrap().port();
    app.set_port("HTTP", busy);

    app.click("HTTP server");
    app.wait_for("HTTP status: Failed");
    // On the card, and in the log
    app.wait_for("✖ Network error: HTTP cannot bind");
    app.wait_for("HTTP server failed");
    assert!(!app.is_on("HTTP server"), "the switch should go back off");

    // Once the port is free, it starts
    drop(blocker);
    app.click("HTTP server");
    app.wait_for("HTTP status: Running");
    assert!(!app.shows("✖ Network error"), "the old error should be gone from the card");
}

#[test]
fn a_missing_folder_is_flagged() {
    let mut app = App::open(&[]);
    assert!(!app.shows("This folder does not exist"));

    let missing = app.dir.path().join("missing");
    app.type_into("Folder", &missing.display().to_string());
    app.wait_for("This folder does not exist");

    app.set_port("HTTP", free_tcp_port());
    app.click("HTTP server");
    app.wait_for("HTTP status: Failed");
    app.wait_for("Path does not exist");
}

#[test]
fn command_line_servers_start_with_the_window() {
    let (http_port, tftp_port) = (free_tcp_port(), free_tcp_port());
    let mut app = App::open(&["-b=127.0.0.1", &format!("--http={}", http_port), &format!("--tftp={}", tftp_port)]);

    app.wait_for("HTTP status: Running");
    app.wait_for("TFTP status: Running");
    assert!(app.is_on("HTTP server") && app.is_on("TFTP server"));
    assert!(!app.is_on("FTP server"));
    app.wait_for(&format!("http://127.0.0.1:{}/", http_port));

    app.click("■ Stop all");
    app.wait_for("HTTP status: Stopped");
    app.wait_for("TFTP status: Stopped");
    assert!(!app.is_on("HTTP server") && !app.is_on("TFTP server"));
}

#[test]
fn uploads_are_off_until_allowed() {
    let mut app = App::open(&[]);
    let port = free_tcp_port();
    app.set_port("HTTP", port);

    app.click("HTTP server");
    app.wait_for("HTTP status: Running");
    assert_eq!(http(port, "PUT", "/up.txt", b"data").0, 405);
    // The setting is locked while a server runs
    assert!(!app.is_enabled("Allow uploads"));

    app.click("HTTP server");
    app.wait_for("HTTP status: Stopped");
    app.click("Allow uploads");
    app.click("HTTP server");
    app.wait_for("HTTP status: Running");

    assert_eq!(http(port, "PUT", "/up.txt", b"data").0, 201);
    assert_eq!(std::fs::read(app.dir.path().join("up.txt")).unwrap(), b"data");
    app.wait_for("uploaded /up.txt");
}

#[test]
fn dhcp_needs_one_interface() {
    let mut app = App::open(&[]);
    app.type_into("Address", "0.0.0.0");
    app.wait_for("Pick one interface as the address");

    app.type_into("Address", "127.0.0.1");
    app.step();
    assert!(!app.shows("Pick one interface as the address"));
    app.wait_for("0 packets");
}

#[test]
fn the_dhcp_pool_can_be_chosen() {
    let mut app = App::open(&["-b=127.0.0.1"]);
    app.set_port("DHCP", free_udp_port());
    app.harness.get_by_label("DHCP first address").set_value_accesskit(50.0);
    app.step();
    app.harness.get_by_label("DHCP last address").set_value_accesskit(60.0);
    app.step();

    app.click("DHCP server");
    app.wait_for("DHCP status: Running");
    app.wait_for("handing out 127.0.0.50 to 127.0.0.60");
    assert!(!app.is_enabled("DHCP first address"), "the pool is locked while serving");
}

#[test]
fn the_dhcp_range_from_the_command_line_is_used() {
    let mut app = App::open(&["-b=127.0.0.1", "--dhcp-range=127.0.0.20-127.0.0.30", &format!("--dhcp={}", free_udp_port())]);
    app.wait_for("DHCP status: Running");
    app.wait_for("handing out 127.0.0.20 to 127.0.0.30");
}

#[test]
fn the_folder_field_completes_subfolders() {
    let mut app = App::open(&[]);
    for dir in ["firmware", "fonts", "logs", ".hidden"] {
        std::fs::create_dir(app.dir.path().join(dir)).unwrap();
    }
    let base = format!("{}{}", app.dir.path().display(), std::path::MAIN_SEPARATOR);

    // Typing without Enter, which would leave the field
    app.harness.get_by_label("Folder").click();
    app.step();
    app.harness.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
    app.step();
    app.harness.get_by_label("Folder").type_text(&format!("{}f", base));
    app.step();
    app.step();
    assert!(app.shows("firmware") && app.shows("fonts"), "the subfolders starting with f are suggested");
    assert!(!app.shows("logs") && !app.shows(".hidden"));

    // Narrow down, and accept with Tab
    app.harness.get_by_label("Folder").type_text("i");
    app.step();
    app.step();
    assert!(!app.shows("fonts"));
    app.harness.key_press(Key::Tab);
    app.step();
    app.step();
    let expected = format!("{}firmware{}", base, std::path::MAIN_SEPARATOR);
    let value = app.harness.get_by_label("Folder").accesskit_node().value().unwrap_or_default().to_string();
    assert_eq!(value, expected);
    assert!(!app.shows("This folder does not exist"));
}

#[test]
fn about_names_the_author() {
    let mut app = App::open(&[]);
    app.click("Help");
    app.click("About Quick-Serve");
    app.wait_for(&format!("By {}", env!("CARGO_PKG_AUTHORS")));
    app.wait_for(&format!("Version {}", env!("CARGO_PKG_VERSION")));
    app.click("Close");
    assert!(!app.shows("Version"));
}

#[test]
fn the_log_can_be_filtered() {
    let mut app = App::open(&[]);
    let port = free_tcp_port();
    app.set_port("HTTP", port);
    app.click("HTTP server");
    app.wait_for("HTTP status: Running");

    http(port, "GET", "/small.txt", b"");
    http(port, "GET", "/missing.txt", b"");
    app.wait_for("\"GET /missing.txt\" 404");
    assert!(app.shows("\"GET /small.txt\" 200"));

    // Text filter
    app.type_into("Filter", "missing");
    app.step();
    assert!(app.shows("\"GET /missing.txt\" 404"));
    assert!(!app.shows("\"GET /small.txt\" 200"));

    // Level filter: warnings only (the 404 is a warning)
    app.type_into("Filter", "");
    app.click("Log level");
    app.click("Warnings");
    assert!(app.shows("\"GET /missing.txt\" 404"));
    assert!(!app.shows("\"GET /small.txt\" 200"));

    // Protocol filter: hide HTTP
    app.click("Show HTTP lines");
    assert!(!app.shows("\"GET /missing.txt\" 404"));
    app.wait_for("No lines match the filters");

    // Clear
    app.click("Show HTTP lines");
    app.click("Clear");
    app.wait_for("Nothing logged yet");
}

/// Regenerates the screenshots of the README, rendered from the UI with wgpu:
/// `cargo test --test ui -- --ignored screenshots`
///
/// Needs a GPU, or a software Vulkan driver (lavapipe), and the default
/// ports to be free.
#[test]
#[ignore]
fn screenshots() {
    let dir = tempfile::Builder::new().prefix("images-").tempdir().unwrap();
    for (name, size) in [("zImage", 6_100_000), ("rootfs.ext4", 48_000_000), ("board.dtb", 41_000), ("u-boot.itb", 720_000)] {
        std::fs::write(dir.path().join(name), vec![0u8; size]).unwrap();
    }
    let mut app = App::open_in(dir, &["--http", "--tftp", "--nfs"], [1120.0, 760.0], 2.0);
    app.wait_for("HTTP status: Running");
    app.wait_for("TFTP status: Running");
    app.wait_for("NFS status: Running");

    let port = Protocol::Http.get_default_port();
    for path in ["/", "/board.dtb", "/zImage", "/rootfs.ext4", "/favicon.ico"] {
        http(port, "GET", path, b"");
    }
    app.wait_for("\"GET /favicon.ico\" 404");

    // A download in progress: a client that stops reading part way
    let mut downloading = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(downloading, "GET /rootfs.ext4 HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut first = vec![0u8; 16 << 20];
    downloading.read_exact(&mut first).unwrap();
    app.wait_for("127.0.0.1 gets /rootfs.ext4");
    // Let the uptime tick past zero
    std::thread::sleep(Duration::from_millis(1500));

    let media = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("media");
    for (theme, file) in [(egui::Theme::Light, "screenshot-light.png"), (egui::Theme::Dark, "screenshot-dark.png")] {
        app.harness.ctx.set_theme(theme);
        for _ in 0..4 {
            app.step();
        }
        let image = app.harness.render().expect("cannot render: is there a GPU or a software Vulkan driver?");
        image.save(media.join(file)).unwrap();
    }
}

#[test]
fn nfs_can_be_switched_on() {
    let mut app = App::open(&[]);
    let port = free_tcp_port();
    app.set_port("NFS", port);
    app.click("NFS server");
    app.wait_for("NFS status: Running");
    // No portmapper: the log says how to mount it, with the port
    app.wait_for(&format!("port={port},mountport={port}"));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok(), "NFS is not listening");

    app.click("NFS server");
    app.wait_for("NFS status: Stopped");
}

#[test]
fn transfers_in_progress_are_shown() {
    let dir = tempfile::tempdir().unwrap();
    // Big enough not to fit in the socket buffers of a client that does not read
    std::fs::write(dir.path().join("big.bin"), vec![7u8; 64 << 20]).unwrap();
    let mut app = App::open_in(dir, &[], [1100.0, 800.0], 1.0);
    let port = free_tcp_port();
    app.set_port("HTTP", port);
    app.click("HTTP server");
    app.wait_for("HTTP status: Running");
    assert!(!app.shows("Transfers"), "no transfers yet");

    // A download that stalls: the client does not read
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(client, "GET /big.bin HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    app.wait_for("Transfers · 1");
    app.wait_for("127.0.0.1 gets /big.bin");
    app.wait_for("of 64.0 MiB");

    // Once the client goes away, so does the transfer
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.shows("Transfers · 1") {
        assert!(Instant::now() < deadline, "the transfer is still shown");
        app.step();
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_login_can_be_required() {
    let mut app = App::open(&[]);
    let port = free_tcp_port();
    app.set_port("HTTP", port);
    app.type_into("Login user", "board");
    app.wait_for("Set a password");
    app.type_into("Login password", "secret");
    app.step();
    assert!(!app.shows("Set a password"));

    app.click("HTTP server");
    app.wait_for("HTTP status: Running");
    app.wait_for("login as board");
    assert_eq!(http(port, "GET", "/small.txt", b"").0, 401);
    assert!(!app.is_enabled("Login password"), "the login is locked while serving");
}

#[test]
fn dhcp_can_tell_clients_what_to_boot() {
    let mut app = App::open(&["-b=127.0.0.1"]);
    app.set_port("DHCP", free_udp_port());
    app.click("Boot…");
    app.click("Boot file");
    app.harness.get_by_label("Boot file").type_text("small.txt");
    app.step();
    app.harness.key_press(Key::Escape);
    app.step();
    app.wait_for("Boots small.txt");

    app.click("DHCP server");
    app.wait_for("DHCP status: Running");
    app.wait_for("Clients are told to boot small.txt over TFTP from 127.0.0.1");
}
