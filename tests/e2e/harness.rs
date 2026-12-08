//! Runs the real `quick-serve` binary and serves a folder of test files.
//!
//! With `QUICK_SERVE_E2E=gui`, the same tests run in the window instead:
//! one `quick-serve-gui`, set up through its widgets for each test (see
//! `window_mode.rs`). It needs a display (`xvfb-run` gives one).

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

/// The servers of a test: a `quick-serve --headless` process, killed on
/// drop, or (with `QUICK_SERVE_E2E=gui`) the shared window, set up for it
pub struct Server {
    backend: Backend,
}

enum Backend {
    Process { child: Child, output: Arc<Mutex<String>> },
    #[cfg(feature = "inspection")]
    Window { turn: crate::window_mode::Turn, from: u64 },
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
        if in_window() {
            return Server::in_window(dir, bind_ip, args);
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_quick-serve"))
            .arg("--headless")
            .arg(format!("--serve-dir={}", dir.display()))
            .arg(format!("--bind-ip={}", bind_ip))
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("cannot start quick-serve");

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
        Server { backend: Backend::Process { child, output } }
    }

    #[cfg(feature = "inspection")]
    fn in_window(dir: &Path, bind_ip: &str, args: &[String]) -> Server {
        let mut turn = crate::window_mode::take_turn();
        turn.stop_all();
        // What it prints from now on is this test's
        let from = std::fs::metadata(turn.log_path()).map(|m| m.len()).unwrap_or(0);
        turn.serve(dir, bind_ip, args);
        Server { backend: Backend::Window { turn, from } }
    }

    #[cfg(not(feature = "inspection"))]
    fn in_window(_: &Path, _: &str, _: &[String]) -> Server {
        panic!("QUICK_SERVE_E2E=gui needs the window built to be driven: cargo test --features inspection --test e2e");
    }

    /// Everything the server printed so far
    pub fn output(&self) -> String {
        match &self.backend {
            Backend::Process { output, .. } => output.lock().unwrap().clone(),
            #[cfg(feature = "inspection")]
            Backend::Window { turn, from } => {
                let log = std::fs::read(turn.log_path()).unwrap_or_default();
                String::from_utf8_lossy(log.get(*from as usize..).unwrap_or_default()).into_owned()
            }
        }
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        match &mut self.backend {
            Backend::Process { child, .. } => child.try_wait().ok().flatten(),
            #[cfg(feature = "inspection")]
            Backend::Window { turn, .. } => turn.exited(),
        }
    }

    /// Waits until the output contains `text`; panics with the output if the
    /// server exits or the time runs out
    pub fn wait_for(&mut self, text: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output().contains(text) {
                return;
            }
            if let Some(status) = self.exited() {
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
            if let Some(status) = self.exited() {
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
        match &mut self.backend {
            Backend::Process { child, .. } => {
                let _ = child.kill();
                let _ = child.wait();
            }
            // After a failure, the next test cleans up instead: failing again
            // here would abort the run
            #[cfg(feature = "inspection")]
            Backend::Window { turn, .. } if !std::thread::panicking() => turn.stop_all(),
            #[cfg(feature = "inspection")]
            Backend::Window { .. } => {}
        }
    }
}

/// `--<protocol>=<port>`
pub fn arg(protocol: &str, port: u16) -> String {
    format!("--{}={}", protocol, port)
}

