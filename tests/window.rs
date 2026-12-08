//! Smoke test of the real window: starts `quick-serve-gui` as a process, which
//! opens an OS window, and drives it over egui's inspection protocol, the way
//! a person would: switching HTTP on, then quitting with Ctrl+Q.
//!
//! This covers what the UI tests (`tests/ui.rs`) cannot: that the window opens
//! and renders on this platform, and that the binary wires everything up.
//!
//! ```sh
//! cargo test --features inspection --test window
//! ```
//!
//! Needs a display. On Linux without one, it is skipped; `xvfb-run` gives one.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::accesskit::{Action, ActionData, NodeId, Node};
use egui_inspection::protocol::{write_message, Request, Response};

#[path = "common/inspector.rs"]
mod inspector;
use inspector::{is_on, Inspector};

/// Starting a window can be slow on a cold CI machine
const TIMEOUT: Duration = Duration::from_secs(60);

fn has_display() -> bool {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        return true;
    }
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The `quick-serve-gui` process, with its output collected
struct App {
    child: Child,
    output: Arc<Mutex<String>>,
}

impl App {
    fn start(args: &[String], inspection_port: u16, settings: &std::path::Path) -> App {
        let mut child = Command::new(env!("CARGO_BIN_EXE_quick-serve-gui"))
            .args(args)
            .env("EGUI_INSPECTION", format!("127.0.0.1:{}", inspection_port))
            .env("QUICK_SERVE_SETTINGS", settings)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("cannot start quick-serve-gui");

        let output = Arc::new(Mutex::new(String::new()));
        for pipe in [Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, Box::new(child.stderr.take().unwrap())] {
            let output = output.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    output.lock().unwrap().push_str(&(line + "\n"));
                }
            });
        }
        App { child, output }
    }

    fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    /// Panics with the app's output if it already exited
    fn check_alive(&mut self) {
        let output = self.output.clone();
        self.check_alive_with(&output);
    }

    fn check_alive_with(&mut self, output: &Mutex<String>) {
        if let Some(status) = self.child.try_wait().unwrap() {
            panic!("quick-serve-gui exited early ({}):\n{}", status, output.lock().unwrap());
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits until a widget whose label contains `label` is shown
fn wait_for(window: &mut Inspector, app: &mut App, label: &str) -> (NodeId, Node) {
    let output = app.output.clone();
    window.wait(label, TIMEOUT, &mut || app.check_alive_with(&output), |w| w.find(label))
}

fn http_get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", path).unwrap();
    let mut response = String::new();
    s.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn the_window_opens_serves_and_quits() {
    if !has_display() {
        eprintln!("No display: skipping the window test (run it under xvfb-run)");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("small.txt"), b"hello from the window\n").unwrap();
    let settings = dir.path().join("settings.ron");
    let (inspection_port, http_port) = (free_port(), free_port());

    let args = vec![format!("--serve-dir={}", dir.path().display()), "--bind-ip=127.0.0.1".to_string()];
    let mut app = App::start(&args, inspection_port, &settings);
    let mut window = Inspector::connect(inspection_port, TIMEOUT, &mut || app.check_alive());

    // The window shows the folder given on the command line, all servers off
    wait_for(&mut window, &mut app, "HTTP status: Stopped");
    let (switch, node) = wait_for(&mut window, &mut app, "HTTP server");
    assert!(!is_on(&node));

    // Pick a free port, and switch HTTP on
    let (port_field, _) = wait_for(&mut window, &mut app, "HTTP port");
    window.act(port_field, Action::SetValue, Some(ActionData::NumericValue(http_port as f64)));
    window.click(switch);
    wait_for(&mut window, &mut app, "HTTP status: Running");

    let response = http_get(http_port, "/small.txt");
    assert!(response.starts_with("HTTP/1.1 200"), "{}", response);
    assert!(response.ends_with("hello from the window\n"), "{}", response);
    wait_for(&mut window, &mut app, "\"GET /small.txt\" 200");

    // It really renders: keep a screenshot to look at
    match window.request(Request::GetScreenshot { pixels_per_point: Some(1.0) }) {
        Response::Screenshot(png) => {
            assert!(png.size[0] >= 640 && png.size[1] >= 480, "a {:?} window", png.size);
            let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("window.png");
            std::fs::write(&path, &png.bytes).unwrap();
            eprintln!("Screenshot of the window: {}", path.display());
        }
        other => panic!("unexpected answer: {:?}", other),
    }

    // Ctrl+Q quits: the servers stop and a summary is printed
    let quit = egui::Event::Key {
        key: egui::Key::Q,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    };
    // The window may close before it answers
    let _ = write_message(&mut window.stream, &Request::ApplyEvents { events: vec![quit] });

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = app.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the window did not close:\n{}", app.output());
        std::thread::sleep(Duration::from_millis(100));
    };
    // Let the output readers catch up
    std::thread::sleep(Duration::from_millis(200));
    let output = app.output();
    assert!(status.success(), "exited with {}:\n{}", status, output);
    assert!(output.contains("HTTP server stopped"), "{}", output);
    assert!(output.contains("Summary"), "{}", output);
    assert!(TcpStream::connect(("127.0.0.1", http_port)).is_err(), "the port is still open");

    // The settings went to the given file, not the user's
    assert!(settings.exists(), "the settings were not saved to QUICK_SERVE_SETTINGS");
}
