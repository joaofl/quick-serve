//! Runs the real `quick-serve` binary and serves a folder of test files.
//!
//! With `QUICK_SERVE_E2E=gui`, the same tests run against the window
//! instead: `quick-serve-gui`, which starts the servers given on its command
//! line, with its UI running. It needs a display (`xvfb-run` gives one).

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a server may take to start
fn start_timeout() -> Duration {
    // A window takes longer, more so with software rendering
    Duration::from_secs(if in_window() { 60 } else { 15 })
}

/// Whether the servers run in the window (`QUICK_SERVE_E2E=gui`)
pub fn in_window() -> bool {
    std::env::var("QUICK_SERVE_E2E").is_ok_and(|v| v == "gui")
}

/// For tests of the headless process itself (exit codes, `-n`, `-t`):
/// whether to skip it, as it does not apply to the window
pub fn headless_only() -> bool {
    if in_window() {
        eprintln!("Skipped with the window: it is about the headless process");
    }
    in_window()
}

/// Deterministic pseudo-random bytes (xorshift), so failures are reproducible
pub fn test_data(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A folder with known files, removed on drop
pub struct Fixture {
    pub dir: tempfile::TempDir,
}

impl Fixture {
    /// Creates:
    /// - `data.bin`: 3 MiB (several HTTP chunks, thousands of TFTP blocks)
    /// - `small.txt`
    /// - `exact.bin`: a multiple of the TFTP block size
    /// - `sub dir/nested file.bin`: names that need URL encoding
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("cannot create temp dir");
        let f = Fixture { dir };
        f.write("data.bin", &test_data(3 * 1024 * 1024 + 123, 1));
        f.write("small.txt", b"hello from quick-serve\n");
        f.write("exact.bin", &test_data(512 * 8, 2));
        std::fs::create_dir(f.path().join("sub dir")).unwrap();
        f.write("sub dir/nested file.bin", &test_data(70_000, 3));
        f
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.path().join(name), data).unwrap();
    }

    pub fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.path().join(name)).unwrap()
    }
}

pub fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

pub fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A running `quick-serve --headless` process, killed on drop
pub struct Server {
    child: Child,
    output: Arc<Mutex<String>>,
    /// Where the window keeps its settings: not the user's
    _settings: Option<tempfile::TempDir>,
}

impl Server {
    /// Starts quick-serve on 127.0.0.1 serving `dir`, with extra `args`
    /// (e.g. `--http=8080`), and waits until all its servers are running.
    pub fn start(dir: &Path, args: &[String]) -> Server {
        let mut server = Server::spawn(dir, "127.0.0.1", args);
        server.wait_for("available at", start_timeout());
        server
    }

    /// Starts quick-serve without waiting for it
    pub fn spawn(dir: &Path, bind_ip: &str, args: &[String]) -> Server {
        let mut settings = None;
        let mut cmd = if in_window() {
            let Some(gui) = option_env!("CARGO_BIN_EXE_quick-serve-gui") else {
                panic!("quick-serve-gui is not built: it needs the ui feature");
            };
            let dir = tempfile::tempdir().unwrap();
            let mut cmd = Command::new(gui);
            cmd.env("QUICK_SERVE_SETTINGS", dir.path().join("settings.ron"));
            settings = Some(dir);
            cmd
        } else {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_quick-serve"));
            cmd.arg("--headless");
            cmd
        };
        cmd.arg(format!("--serve-dir={}", dir.display()))
            .arg(format!("--bind-ip={}", bind_ip))
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("cannot start quick-serve");

        let output = Arc::new(Mutex::new(String::new()));
        for stream in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let output = output.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let mut out = output.lock().unwrap();
                    out.push_str(&line);
                    out.push('\n');
                }
            });
        }

        Server { child, output, _settings: settings }
    }

    /// Everything the server printed so far
    pub fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    /// Waits until the output contains `text`; panics with the output if the
    /// server exits or the time runs out
    pub fn wait_for(&mut self, text: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output().contains(text) {
                return;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                // Let the reader threads catch up
                std::thread::sleep(Duration::from_millis(100));
                panic!("quick-serve exited ({}) before printing {:?}:\n{}", status, text, self.output());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("quick-serve did not print {:?} within {:?}:\n{}", text, timeout, self.output());
    }

    /// Waits for the process to exit by itself
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                std::thread::sleep(Duration::from_millis(100));
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `--<protocol>=<port>`
pub fn arg(protocol: &str, port: u16) -> String {
    format!("--{}={}", protocol, port)
}

