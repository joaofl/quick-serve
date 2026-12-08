//! Runs the e2e tests' servers in one `quick-serve-gui` window, set up
//! through its widgets for each test: folder, address, uploads, login, DHCP
//! pool and boot file, ports, switches. Tests take turns on it.
//!
//! The window closes when the tests end, unless `QUICK_SERVE_E2E_KEEP=1`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use egui::accesskit::{Action, ActionData, Node, NodeId};

#[path = "../common/inspector.rs"]
mod inspector;
use inspector::{is_on, text_of, Inspector};

const TIMEOUT: Duration = Duration::from_secs(60);
const PROTOCOLS: [&str; 5] = ["HTTP", "TFTP", "FTP", "NFS", "DHCP"];

struct Window {
    child: Child,
    inspector: Inspector,
    /// Where it writes its output (and keeps its settings)
    dir: PathBuf,
}

static WINDOW: Mutex<Option<Window>> = Mutex::new(None);

/// The window, for the calling test alone; opened on first use
pub struct Turn(MutexGuard<'static, Option<Window>>);

pub fn take_turn() -> Turn {
    let mut guard = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(open());
    }
    Turn(guard)
}

fn keep_open() -> bool {
    std::env::var("QUICK_SERVE_E2E_KEEP").is_ok_and(|v| v == "1")
}

fn open() -> Window {
    let dir = tempfile::Builder::new().prefix("quick-serve-e2e-").tempdir().unwrap().keep();
    let log = std::fs::File::create(dir.join("output.log")).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    // Its output goes to a file rather than a pipe, so that a window kept
    // open after the tests can go on writing
    let mut child = Command::new(env!("CARGO_BIN_EXE_quick-serve-gui"))
        .env("EGUI_INSPECTION", format!("127.0.0.1:{}", port))
        .env("QUICK_SERVE_SETTINGS", dir.join("settings.ron"))
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("cannot start quick-serve-gui");
    let log_path = dir.join("output.log");
    let inspector = Inspector::connect(port, TIMEOUT, &mut || {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("quick-serve-gui exited ({}):\n{}", status, std::fs::read_to_string(&log_path).unwrap_or_default());
        }
    });

    extern "C" fn at_exit() {
        let mut guard = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut window) = guard.take() {
            if keep_open() {
                eprintln!("The window stays open; its output: {}", window.dir.join("output.log").display());
            } else {
                let _ = window.child.kill();
                let _ = window.child.wait();
                let _ = std::fs::remove_dir_all(&window.dir);
            }
        }
    }
    // SAFETY: registers a plain function, run once when the tests end
    unsafe { libc::atexit(at_exit) };

    Window { child, inspector, dir }
}

impl Turn {
    fn window(&mut self) -> &mut Window {
        self.0.as_mut().unwrap()
    }

    pub fn log_path(&self) -> PathBuf {
        self.0.as_ref().unwrap().dir.join("output.log")
    }

    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.window().child.try_wait().ok().flatten()
    }

    fn wait<T>(&mut self, what: &str, check: impl FnMut(&mut Inspector) -> Option<T>) -> T {
        let window = self.0.as_mut().unwrap();
        let child = &mut window.child;
        window.inspector.wait(what, TIMEOUT, &mut || {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("quick-serve-gui exited ({})", status);
            }
        }, check)
    }

    fn named(&mut self, name: &str) -> (NodeId, Node) {
        self.wait(name, |w| w.named(name))
    }

    fn set_text(&mut self, name: &str, text: &str) {
        let (id, node) = self.named(name);
        if node.value().unwrap_or_default() != text {
            self.window().inspector.act(id, Action::SetValue, Some(ActionData::Value(text.into())));
            self.wait(&format!("{} = {:?}", name, text), |w| w.named(name).filter(|(_, n)| n.value().unwrap_or_default() == text));
        }
    }

    /// A password: what it holds is not shown, so it is set every time
    fn set_secret(&mut self, name: &str, text: &str) {
        let (id, _) = self.named(name);
        self.window().inspector.act(id, Action::SetValue, Some(ActionData::Value(text.into())));
        // Let a frame take it
        self.named(name);
    }

    fn set_number(&mut self, name: &str, value: f64) {
        let (id, _) = self.named(name);
        self.window().inspector.act(id, Action::SetValue, Some(ActionData::NumericValue(value)));
        self.wait(&format!("{} = {}", name, value), |w| w.named(name).filter(|(_, n)| n.numeric_value() == Some(value)));
    }

    fn set_on(&mut self, name: &str, on: bool) {
        let (id, node) = self.named(name);
        if is_on(&node) != on {
            self.window().inspector.click(id);
            self.wait(&format!("{} {}", name, if on { "on" } else { "off" }), |w| w.named(name).filter(|(_, n)| is_on(n) == on));
        }
    }

    /// Sets the window up as `quick-serve-gui <args>` would be, and switches
    /// the servers named on
    pub fn serve(&mut self, dir: &Path, bind_ip: &str, args: &[String]) {
        let mut upload = false;
        let mut auth = ("", "");
        let mut pool = (100.0, 199.0);
        let mut boot_file = "";
        let mut servers = vec![];
        for arg in args {
            let (name, value) = arg.trim_start_matches('-').split_once('=').unwrap_or((arg.trim_start_matches('-'), ""));
            match name {
                "upload" | "u" => upload = true,
                "auth" => auth = value.split_once(':').expect("--auth=USER:PASSWORD"),
                "dhcp-range" => {
                    let (first, last) = value.split_once('-').expect("--dhcp-range=FIRST-LAST, as host numbers");
                    pool = (first.parse().unwrap(), last.parse().unwrap());
                }
                "boot-file" => boot_file = value,
                p if PROTOCOLS.contains(&p.to_uppercase().as_str()) => servers.push((p.to_uppercase(), value.parse::<f64>().unwrap())),
                _ => panic!("{} is not supported with the window", arg),
            }
        }

        // Only this test's lines in the log
        let (clear, _) = self.named("Clear");
        self.window().inspector.click(clear);

        self.set_text("Folder", &dir.display().to_string());
        self.set_text("Address", bind_ip);
        self.set_on("Allow uploads", upload);
        self.set_text("Login user", auth.0);
        self.set_secret("Login password", auth.1);
        // DHCP needs a single address: there is no pool nor boot file otherwise
        if !bind_ip.parse::<std::net::IpAddr>().unwrap().is_unspecified() {
            self.set_number("DHCP last address", 254.0);
            self.set_number("DHCP first address", pool.0);
            self.set_number("DHCP last address", pool.1);
            self.set_boot_file(boot_file);
        }

        for (protocol, port) in &servers {
            self.set_number(&format!("{} port", protocol), *port);
            self.set_on(&format!("{} server", protocol), true);
        }
    }

    fn set_boot_file(&mut self, file: &str) {
        let (button, node) = self.wait("the boot menu", |w| w.find("Boot…").or_else(|| w.find("Boots ")));
        if file.is_empty() && text_of(&node) == Some("Boot…") {
            return;
        }
        self.window().inspector.click(button);
        self.set_text("Boot file", file);
        self.window().inspector.key(egui::Key::Escape, egui::Modifiers::NONE);
        self.wait("the boot menu closed", |w| w.named("Boot file").is_none().then_some(()));
    }

    /// Stops every server, and leaves the window on a folder that exists
    pub fn stop_all(&mut self) {
        if let Some((id, node)) = self.window().inspector.named("■ Stop all") {
            if !node.is_disabled() {
                self.window().inspector.click(id);
            }
        }
        self.wait("all servers stopped", |w| {
            let busy = w.shown().iter().any(|t| PROTOCOLS.iter().any(|p| t.starts_with(&format!("{} status: Running", p)) || t.starts_with(&format!("{} status: Starting", p))));
            (!busy).then_some(())
        });
        let here = std::env::current_dir().unwrap().display().to_string();
        self.set_text("Folder", &here);
    }
}
