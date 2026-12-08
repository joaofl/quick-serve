use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Align, Align2, Color32, DragValue, FontId, Key, KeyboardShortcut, Layout, Modifiers, RichText, Sense, Stroke, TextEdit};
use log::Level;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::Sender;

use crate::servers::stats::{self, human_bytes, human_duration, ServerState};
use crate::servers::transfers;
use crate::ui::toggle_switch::toggle;
use crate::utils::logger::{LogBuffer, LogEntry};
use crate::utils::net::{self, LocalAddr};
use crate::{Cli, CommandMsg, Protocol, PROTOCOL_LIST};

/// How often the window refreshes to pick up new logs and counters
const REFRESH: Duration = Duration::from_millis(250);

/// Host numbers the DHCP server hands out by default: `.100` to `.199`
const DEFAULT_DHCP_POOL: [u8; 2] = [100, 199];

/// The window icon, also shown in the About dialog
const ICON_PNG: &[u8] = include_bytes!("../../media/icon.png");

/// Settings remembered between runs
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    path: String,
    bind_ip: String,
    /// Indexed by `Protocol::index()`
    ports: Vec<u16>,
    auto_scroll: bool,
    /// Most verbose level shown in the log: 1=error … 5=trace
    log_level: u8,
    /// Let clients upload files
    allow_upload: bool,
    /// First and last host number the DHCP server hands out, in the
    /// subnet of the address it serves on
    dhcp_pool: [u8; 2],
    /// File the DHCP server tells clients to boot over TFTP
    boot_file: String,
    /// User HTTP and FTP clients must log in as; empty for no login
    auth_user: String,
    /// Not saved: it would be in plain text
    #[serde(skip)]
    auth_password: String,
}

impl Default for Settings {
    fn default() -> Self {
        let mut ports = vec![0u16; PROTOCOL_LIST.len()];
        for p in PROTOCOL_LIST {
            ports[p.index()] = p.get_default_port();
        }
        Settings {
            path: std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| ".".into()),
            bind_ip: "127.0.0.1".into(),
            ports,
            auto_scroll: true,
            log_level: Level::Info as u8,
            allow_upload: false,
            dhcp_pool: DEFAULT_DHCP_POOL,
            boot_file: String::new(),
            auth_user: String::new(),
            auth_password: String::new(),
        }
    }
}

/// Measures the transfer rate over the last second
struct RateMeter {
    last: Instant,
    last_bytes: u64,
    rate: f64,
}

impl RateMeter {
    fn new() -> Self {
        RateMeter { last: Instant::now(), last_bytes: 0, rate: 0.0 }
    }

    fn update(&mut self, bytes: u64) {
        let dt = self.last.elapsed().as_secs_f64();
        if dt >= 1.0 {
            self.rate = bytes.saturating_sub(self.last_bytes) as f64 / dt;
            self.last = Instant::now();
            self.last_bytes = bytes;
        }
    }
}

pub struct UI {
    settings: Settings,
    /// Whether each server was asked to run, indexed by `Protocol::index()`
    enabled: [bool; PROTOCOL_LIST.len()],
    /// Whether the addresses of each running server were logged
    announced: [bool; PROTOCOL_LIST.len()],
    interfaces: Vec<LocalAddr>,
    log_protocols: [bool; PROTOCOL_LIST.len()],
    log_general: bool,
    log_search: String,
    rate: RateMeter,
    sender: Sender<CommandMsg>,
    logs: LogBuffer,
    /// Height of the tallest card of each row in the last frame, so all
    /// cards of a row get the same height
    card_heights: [f32; PROTOCOL_LIST.len()],
    /// Subfolders of the folder being typed: (folder, names)
    folder_listing: (String, Vec<String>),
    show_about: bool,
    icon: Option<egui::TextureHandle>,
    /// Where the window goes when closed while serving
    #[cfg(feature = "tray")]
    tray: Option<super::tray::Tray>,
    /// Quitting, rather than closing to the tray
    quitting: bool,
}

impl UI {
    pub fn new(cc: &eframe::CreationContext<'_>, sender: Sender<CommandMsg>, logs: LogBuffer, cli: &Cli) -> Self {
        let mut settings: Settings = cc.storage
            .and_then(|s| eframe::get_value(s, eframe::APP_KEY))
            .unwrap_or_default();
        // Saved before a protocol was added: it gets its default port
        for p in PROTOCOL_LIST {
            if settings.ports.len() <= p.index() {
                settings.ports.resize(p.index() + 1, 0);
            }
            if settings.ports[p.index()] == 0 {
                settings.ports[p.index()] = p.get_default_port();
            }
        }

        // Servers requested on the command line override the saved settings,
        // and are started right away
        let requested: Vec<(Protocol, u16)> = [
            (Protocol::Http, cli.http),
            (Protocol::Tftp, cli.tftp),
            (Protocol::Nfs, cli.nfs),
            (Protocol::Ftp, cli.ftp),
            (Protocol::Dhcp, cli.dhcp),
        ]
        .into_iter()
        .filter_map(|(p, port)| port.map(|port| (p, port as u16)))
        .collect();

        // Options given on the command line override the saved settings
        if let Some(dir) = &cli.serve_dir {
            settings.path = dir.clone();
        }
        if let Some(ip) = &cli.bind_ip {
            settings.bind_ip = ip.clone();
        }
        if cli.upload {
            settings.allow_upload = true;
        }
        if let Some(file) = &cli.boot_file {
            settings.boot_file = file.clone();
        }
        if let Some((user, password)) = cli.auth.as_deref().and_then(|a| a.split_once(':')) {
            settings.auth_user = user.to_string();
            settings.auth_password = password.to_string();
        }
        if let Some(range) = &cli.dhcp_range {
            match parse_pool(range) {
                Some(pool) => settings.dhcp_pool = pool,
                None => log::warn!("Ignoring the DHCP range '{}': use FIRST-LAST, e.g. 100-150", range),
            }
        }
        if !requested.is_empty() {
            for (p, port) in &requested {
                settings.ports[p.index()] = *port;
            }
        }

        let mut ui = UI {
            settings,
            enabled: [false; PROTOCOL_LIST.len()],
            announced: [false; PROTOCOL_LIST.len()],
            interfaces: net::local_ipv4_addrs(),
            log_protocols: [true; PROTOCOL_LIST.len()],
            log_general: true,
            log_search: String::new(),
            rate: RateMeter::new(),
            sender,
            logs,
            card_heights: [0.0; PROTOCOL_LIST.len()],
            folder_listing: (String::new(), vec![]),
            show_about: false,
            icon: None,
            #[cfg(feature = "tray")]
            tray: None,
            quitting: false,
        };

        for (p, _) in &requested {
            ui.start(p);
        }
        ui
    }

    /// Puts the app in the system tray: closing the window while serving
    /// then keeps serving, and the tray brings the window back
    #[cfg(feature = "tray")]
    pub fn with_tray(mut self, tray: Option<super::tray::Tray>) -> Self {
        self.tray = tray;
        self
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Hides the window instead of closing it, when serving with a tray
    fn close_to_tray(&mut self, ctx: &egui::Context) {
        #[cfg(feature = "tray")]
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.tray.is_some() && self.any_enabled() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            log::info!("Still serving: quick-serve is in the system tray");
        }
        #[cfg(not(feature = "tray"))]
        let _ = ctx;
    }

    /// Does what was asked from the tray, and keeps it up to date
    #[cfg(feature = "tray")]
    fn tray_logic(&mut self, ctx: &egui::Context) {
        use super::tray::TrayAction;
        let Some(tray) = &self.tray else { return };
        for action in tray.actions() {
            match action {
                TrayAction::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayAction::StopAll => self.stop_all(),
                TrayAction::Quit => self.quit(ctx),
            }
        }
        let running: Vec<&str> = PROTOCOL_LIST.iter().filter(|p| self.enabled[p.index()]).map(|p| p.display_name()).collect();
        if let Some(tray) = &mut self.tray {
            tray.set_serving(&running);
        }
    }

    /// Replaces the list of local interfaces, for tests and screenshots
    #[doc(hidden)]
    pub fn set_interfaces(&mut self, interfaces: Vec<LocalAddr>) {
        self.interfaces = interfaces;
    }

    fn any_enabled(&self) -> bool {
        self.enabled.iter().any(|e| *e)
    }

    fn start(&mut self, p: &Protocol) {
        // Mark it starting right away, so a failure from a previous attempt
        // is not mistaken for a failure of this one
        stats::stats(p).mark_starting();
        self.enabled[p.index()] = true;
        let msg = CommandMsg {
            start: true,
            protocol: p.clone(),
            port: self.settings.ports[p.index()],
            bind_ip: self.settings.bind_ip.trim().to_string(),
            path: self.settings.path.trim().to_string(),
            allow_upload: self.settings.allow_upload,
            dhcp_range: format!("{}-{}", self.settings.dhcp_pool[0], self.settings.dhcp_pool[1]),
            boot_file: self.settings.boot_file.trim().to_string(),
            auth: self.auth(),
        };
        if let Err(e) = self.sender.send(msg) {
            log::error!("Failed to send start command: {}", e);
        }
    }

    /// `USER:PASSWORD`, or empty when no login is asked for
    fn auth(&self) -> String {
        let user = self.settings.auth_user.trim();
        if user.is_empty() {
            String::new()
        } else {
            format!("{}:{}", user, self.settings.auth_password)
        }
    }

    fn stop(&mut self, p: &Protocol) {
        self.enabled[p.index()] = false;
        let msg = CommandMsg { start: false, protocol: p.clone(), ..Default::default() };
        if let Err(e) = self.sender.send(msg) {
            log::error!("Failed to send stop command: {}", e);
        }
    }

    fn stop_all(&mut self) {
        for p in PROTOCOL_LIST {
            if self.enabled[p.index()] {
                self.stop(p);
            }
        }
    }

    /// Switches off the servers that failed to start
    fn sync_with_servers(&mut self) {
        for p in PROTOCOL_LIST {
            let state = stats::stats(p).state();
            if self.enabled[p.index()] && state == ServerState::Failed {
                self.stop(p);
            }
            // Say where it can be reached, once it is up
            let up = self.enabled[p.index()] && state == ServerState::Running;
            if up && !self.announced[p.index()] {
                crate::servers::server::log_reachable_urls(p, &self.settings.bind_ip, self.settings.ports[p.index()]);
            }
            self.announced[p.index()] = up;
        }
    }

    /// Addresses clients can use to reach the servers, best first
    fn hosts(&self) -> Vec<IpAddr> {
        match self.settings.bind_ip.trim().parse::<IpAddr>() {
            Ok(ip) if ip.is_unspecified() => {
                let hosts: Vec<IpAddr> = self.interfaces.iter().map(|a| a.ip).collect();
                if hosts.is_empty() { vec![ip] } else { hosts }
            }
            Ok(ip) => vec![ip],
            Err(_) => vec![],
        }
    }

    fn set_path(&mut self, path: &Path) {
        let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
        self.settings.path = dir.display().to_string();
    }

    fn browse(&mut self) {
        let mut dialog = rfd::FileDialog::new();
        if Path::new(&self.settings.path).is_dir() {
            dialog = dialog.set_directory(&self.settings.path);
        }
        if let Some(path) = dialog.pick_folder() {
            self.set_path(&path);
        }
    }

    ////////////////////////////////////////////////////////////////////////
    // Sections
    ////////////////////////////////////////////////////////////////////////

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                let locked = self.any_enabled();
                if ui.add_enabled(!locked, egui::Button::new("Choose folder…").shortcut_text("Ctrl+O")).clicked() {
                    self.browse();
                    ui.close();
                }
                if ui.button("Open folder in file manager").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(file_url(&self.settings.path)));
                    ui.close();
                }
                ui.separator();
                if ui.add_enabled(locked, egui::Button::new("Stop all servers")).clicked() {
                    self.stop_all();
                    ui.close();
                }
                ui.separator();
                if ui.add(egui::Button::new("Quit").shortcut_text("Ctrl+Q")).clicked() {
                    self.quit(&ui.ctx().clone());
                }
            });

            ui.menu_button("View", |ui| {
                let zoom = ui.ctx().zoom_factor();
                ui.horizontal(|ui| {
                    ui.label("Zoom");
                    if ui.button("−").clicked() {
                        ui.ctx().set_zoom_factor((zoom - 0.1).max(0.5));
                    }
                    ui.label(format!("{:.0}%", zoom * 100.0));
                    if ui.button("+").clicked() {
                        ui.ctx().set_zoom_factor((zoom + 0.1).min(2.5));
                    }
                    if ui.button("Reset").clicked() {
                        ui.ctx().set_zoom_factor(1.0);
                    }
                });
                ui.separator();
                if ui.button("Reset counters").clicked() {
                    for p in PROTOCOL_LIST {
                        stats::stats(p).reset_counters();
                    }
                    self.rate = RateMeter::new();
                    ui.close();
                }
            });

            ui.menu_button("Help", |ui| {
                if ui.button("About Quick-Serve").clicked() {
                    self.show_about = true;
                    ui.close();
                }
                ui.separator();
                if ui.button("Project page").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(env!("CARGO_PKG_REPOSITORY")));
                    ui.close();
                }
                if ui.button("Report an issue").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(concat!(env!("CARGO_PKG_REPOSITORY"), "/issues")));
                    ui.close();
                }
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                egui::widgets::global_theme_preference_buttons(ui);
            });
        });
    }

    fn settings_section(&mut self, ui: &mut egui::Ui) {
        let locked = self.any_enabled();
        let lock_hint = "Stop all servers to change this";

        egui::Grid::new("settings")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                // Folder
                let folder_label = ui.label("Folder");
                ui.horizontal(|ui| {
                    let valid = Path::new(self.settings.path.trim()).is_dir();
                    let buttons_width = 150.0;
                    let mut edit = TextEdit::singleline(&mut self.settings.path)
                        .hint_text("Folder to serve")
                        .desired_width((ui.available_width() - buttons_width).max(150.0));
                    if !valid {
                        edit = edit.text_color(error_color(ui));
                    }
                    // Suggests the subfolders of the folder typed so far
                    let id = ui.make_persistent_id("folder");
                    let focused = ui.memory(|m| m.has_focus(id));
                    let listing = &mut self.folder_listing;
                    ui.add_enabled_ui(!locked, |ui| {
                        let output = egui::CompletionPopup::new(id)
                            .word_boundary(is_path_separator)
                            .show(ui, edit, |q| {
                                if !focused || q.word.is_empty() {
                                    return vec![];
                                }
                                let parent: String = q.text.chars().take(q.word_range.start.0).collect();
                                subfolder_suggestions(listing, &parent, q.word)
                            });
                        let _ = output.text_edit.response.response.clone().labelled_by(folder_label.id);
                    }).response.on_disabled_hover_text(lock_hint);
                    if ui.add_enabled(!locked, egui::Button::new("Browse…"))
                        .on_hover_text("Choose the folder to serve (Ctrl+O), or drop one on the window")
                        .on_disabled_hover_text(lock_hint)
                        .clicked()
                    {
                        self.browse();
                    }
                    if ui.add_enabled(valid, egui::Button::new("↗"))
                        .on_hover_text("Open in the file manager")
                        .clicked()
                    {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(file_url(&self.settings.path)));
                    }
                });
                ui.end_row();

                if !Path::new(self.settings.path.trim()).is_dir() {
                    ui.label("");
                    ui.label(RichText::new("✖ This folder does not exist").color(error_color(ui)).small());
                    ui.end_row();
                }

                // Address
                let address_label = ui.label("Address");
                ui.horizontal(|ui| {
                    let valid = self.settings.bind_ip.trim().parse::<IpAddr>().is_ok();
                    let mut edit = TextEdit::singleline(&mut self.settings.bind_ip)
                        .hint_text("IP address")
                        .font(egui::TextStyle::Monospace)
                        .desired_width(150.0);
                    if !valid {
                        edit = edit.text_color(error_color(ui));
                    }
                    ui.add_enabled(!locked, edit).labelled_by(address_label.id).on_disabled_hover_text(lock_hint);

                    let current = self.settings.bind_ip.trim().to_string();
                    let selected = describe_bind_ip(&current, &self.interfaces);
                    ui.add_enabled_ui(!locked, |ui| {
                        let combo = egui::ComboBox::from_id_salt("bind_ip")
                            .selected_text(selected)
                            .width(230.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.settings.bind_ip, "0.0.0.0".to_string(), "All interfaces  (0.0.0.0)");
                                for a in &self.interfaces {
                                    ui.selectable_value(&mut self.settings.bind_ip, a.ip.to_string(), format!("{}  ({})", a.interface, a.ip));
                                }
                            });
                        let _ = combo.response.accessible_name("Interface");
                    }).response.on_disabled_hover_text(lock_hint);

                    if ui.button("⟳").on_hover_text("Refresh the list of interfaces").clicked() {
                        self.interfaces = net::local_ipv4_addrs();
                    }
                });
                ui.end_row();

                // Uploads and login
                ui.label("");
                ui.horizontal(|ui| {
                    ui.add_enabled(!locked, egui::Checkbox::new(&mut self.settings.allow_upload, "Allow uploads"))
                        .on_hover_text("Let clients upload files: HTTP PUT (and an upload button on listings), FTP and TFTP")
                        .on_disabled_hover_text(lock_hint);
                    ui.add_space(16.0);
                    let login_hint = "Optional: HTTP and FTP clients must log in with this user and password. TFTP has no login.";
                    ui.label("Login").on_hover_text(login_hint);
                    ui.add_enabled(!locked, TextEdit::singleline(&mut self.settings.auth_user).hint_text("user").desired_width(90.0))
                        .accessible_name("Login user")
                        .on_hover_text(login_hint)
                        .on_disabled_hover_text(lock_hint);
                    ui.add_enabled(!locked, TextEdit::singleline(&mut self.settings.auth_password).password(true).hint_text("password").desired_width(110.0))
                        .accessible_name("Login password")
                        .on_hover_text(login_hint)
                        .on_disabled_hover_text(lock_hint);
                    let user = self.settings.auth_user.trim();
                    if !user.is_empty() && self.settings.auth_password.is_empty() {
                        ui.label(RichText::new("⚠ Set a password").small().color(state_color(ServerState::Starting, ui)));
                    }
                });
                ui.end_row();
            });
    }

    fn servers_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Servers").strong().size(15.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(self.any_enabled(), egui::Button::new("■ Stop all")).clicked() {
                    self.stop_all();
                }
            });
        });
        ui.add_space(4.0);

        let width = ui.available_width();
        let columns = if width >= 1050.0 { 5 } else if width >= 640.0 { 3 } else { 2 };
        let hosts = self.hosts();
        for (r, row) in PROTOCOL_LIST.chunks(columns).enumerate() {
            // Every card of a row is as tall as the tallest one was
            let min_height = self.card_heights[r];
            let mut tallest: f32 = 0.0;
            ui.columns(columns, |cols| {
                for (col, p) in cols.iter_mut().zip(row.iter()) {
                    tallest = tallest.max(self.protocol_card(col, p, &hosts, min_height));
                }
            });
            if (tallest - min_height).abs() > 0.5 {
                self.card_heights[r] = tallest;
                ui.ctx().request_repaint();
            }
            ui.add_space(6.0);
        }
    }

    /// Shows the card of a server, at least `min_height` tall; returns the
    /// height its content needs
    fn protocol_card(&mut self, ui: &mut egui::Ui, p: &Protocol, hosts: &[IpAddr], min_height: f32) -> f32 {
        let i = p.index();
        let st = stats::stats(p);
        let state = st.state();
        let color = protocol_color(p, ui.visuals().dark_mode);
        let enabled = self.enabled[i];
        let running = state == ServerState::Running;

        let border = if running { color } else { ui.visuals().widgets.noninteractive.bg_stroke.color };

        egui::Frame::group(ui.style())
            .fill(ui.visuals().faint_bg_color)
            .stroke(Stroke::new(if running { 1.5 } else { 1.0 }, border))
            .corner_radius(8.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(min_height);
                let top = ui.cursor().min.y;

                // Title and switch
                ui.horizontal(|ui| {
                    ui.label(RichText::new(p.display_name()).strong().size(17.0).color(color));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut on = enabled;
                        let resp = ui.add(toggle(&mut on, format!("{} server", p.display_name())))
                            .on_hover_text(if enabled { "Stop the server" } else { "Start the server" });
                        if resp.clicked() {
                            if on { self.start(p) } else { self.stop(p) }
                        }
                    });
                });

                // Status
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.5, state_color(state, ui));
                    let text = match (state, st.uptime()) {
                        (ServerState::Running, Some(t)) => format!("Running · {}", human_duration(t)),
                        (ServerState::Starting, _) => "Starting…".to_string(),
                        (s, _) => s.label().to_string(),
                    };
                    let name = p.display_name();
                    ui.label(RichText::new(&text).color(state_color(state, ui)))
                        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, format!("{} status: {}", name, text)));
                });
                ui.add_space(4.0);

                // Port
                ui.horizontal(|ui| {
                    ui.label("Port");
                    ui.add_enabled(!enabled, DragValue::new(&mut self.settings.ports[i]).range(1..=65535))
                        .accessible_name(format!("{} port", p.display_name()))
                        .on_disabled_hover_text("Stop the server to change its port");
                    if self.settings.ports[i] != p.get_default_port()
                        && !enabled
                        && ui.small_button("↺").on_hover_text(format!("Default: {}", p.get_default_port())).clicked()
                    {
                        self.settings.ports[i] = p.get_default_port();
                    }
                });

                // Address
                let port = self.settings.ports[i];
                let bind_all = self.settings.bind_ip.trim().parse::<IpAddr>().map(|ip| ip.is_unspecified()).unwrap_or(false);
                ui.horizontal(|ui| {
                    if *p == Protocol::Dhcp {
                        self.dhcp_pool_row(ui, hosts.first().filter(|_| !bind_all), enabled);
                        return;
                    }
                    let Some(first) = hosts.first() else {
                        ui.label(RichText::new("Invalid address").small().color(error_color(ui)));
                        return;
                    };
                    let url = p.url(first, port);
                    let text = RichText::new(&url).monospace().small();
                    if running && *p == Protocol::Http {
                        if ui.link(text).on_hover_text("Open in the browser").clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(&url));
                        }
                    } else if running {
                        ui.label(text);
                    } else {
                        ui.label(text.weak());
                    }
                    let copy = ui.small_button(RichText::new("Copy").small())
                        .accessible_name(format!("Copy {} address", p.display_name()));
                    if *p == Protocol::Nfs {
                        // An NFS address is no use alone: copy how to mount it
                        let mount = crate::servers::nfs::mount_command(&first.to_string(), port);
                        if copy.on_hover_text(format!("Copy the mount command:\n{}", mount)).clicked() {
                            ui.ctx().copy_text(mount);
                        }
                    } else if copy.on_hover_text("Copy the address").clicked() {
                        ui.ctx().copy_text(url.clone());
                    }
                    if hosts.len() > 1 {
                        ui.menu_button(RichText::new(format!("+{}", hosts.len() - 1)).small(), |ui| {
                            ui.label(RichText::new("Click to copy").weak().small());
                            for h in hosts {
                                let u = p.url(h, port);
                                if ui.button(RichText::new(&u).monospace()).clicked() {
                                    ui.ctx().copy_text(u);
                                    ui.close();
                                }
                            }
                        }).response.on_hover_text("Other addresses");
                    }
                });

                // Counters
                let s = st.snapshot();
                match p {
                    Protocol::Dhcp if bind_all => {
                        ui.add(egui::Label::new(RichText::new("⚠ Pick one interface as the address").small().color(state_color(ServerState::Starting, ui))).wrap())
                            .on_hover_text("The DHCP server hands out addresses in the subnet of the interface it serves on");
                    }
                    Protocol::Dhcp => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("{} packets", s.requests)).small().weak());
                            self.boot_menu(ui, enabled);
                        });
                    }
                    Protocol::Ftp | Protocol::Nfs => {
                        ui.label(RichText::new(format!("{} files · {} sent · {} received", s.transfers, human_bytes(s.bytes_sent), human_bytes(s.bytes_received))).small().weak());
                    }
                    Protocol::Http | Protocol::Tftp => {
                        ui.label(RichText::new(format!("{} requests · {} files · {}", s.requests, s.transfers, human_bytes(s.bytes_sent))).small().weak());
                    }
                }

                if state == ServerState::Failed {
                    if let Some(err) = st.error() {
                        ui.add(egui::Label::new(RichText::new(format!("✖ {}", err)).small().color(error_color(ui))).wrap());
                    }
                }
                ui.cursor().min.y - top - ui.spacing().item_spacing.y
            })
            .inner
    }

    /// The addresses the DHCP server hands out: two host numbers in the
    /// subnet of `server` (when known)
    fn dhcp_pool_row(&mut self, ui: &mut egui::Ui, server: Option<&IpAddr>, enabled: bool) {
        let label = ui.label("Pool");
        let [first, last] = self.settings.dhcp_pool;
        let lock = "Stop the server to change its pool";
        ui.add_enabled(!enabled, DragValue::new(&mut self.settings.dhcp_pool[0]).range(1..=last).prefix("."))
            .accessible_name("DHCP first address")
            .on_disabled_hover_text(lock);
        ui.label("–");
        ui.add_enabled(!enabled, DragValue::new(&mut self.settings.dhcp_pool[1]).range(first..=254).prefix("."))
            .accessible_name("DHCP last address")
            .on_disabled_hover_text(lock);
        let hint = match server {
            Some(IpAddr::V4(ip)) => {
                let o = ip.octets();
                let [first, last] = self.settings.dhcp_pool;
                format!("Hands out {}.{}.{}.{} to {}.{}.{}.{}", o[0], o[1], o[2], first, o[0], o[1], o[2], last)
            }
            _ => "Host numbers handed out, in the subnet of the address".to_string(),
        };
        label.on_hover_text(hint);
        if self.settings.dhcp_pool != DEFAULT_DHCP_POOL
            && !enabled
            && ui.small_button("↺").on_hover_text("Default: .100 to .199").clicked()
        {
            self.settings.dhcp_pool = DEFAULT_DHCP_POOL;
        }
    }

    /// Network boot: the file the DHCP server tells clients to boot
    fn boot_menu(&mut self, ui: &mut egui::Ui, enabled: bool) {
        let file = self.settings.boot_file.trim();
        let text = if file.is_empty() { "Boot…".to_string() } else { format!("Boots {}", short_name(file)) };
        ui.add_enabled_ui(!enabled, |ui| {
            // Stays open while typing in it
            let config = egui::containers::menu::MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
            egui::containers::menu::MenuButton::new(RichText::new(text).small()).config(config).ui(ui, |ui| {
                let label = ui.label("Boot file");
                ui.add(TextEdit::singleline(&mut self.settings.boot_file).hint_text("e.g. zImage or pxelinux.0").desired_width(220.0))
                    .labelled_by(label.id);
                ui.label(RichText::new("Clients are told to fetch it over TFTP\nfrom the served folder, to boot from the network.\nSwitch TFTP on too. Empty for none.").small().weak());
            }).0
        }).response.on_hover_text("Network boot: the file clients are told to boot").on_disabled_hover_text("Stop the server to change its boot file");
    }

    fn about(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }
        if self.icon.is_none() {
            self.icon = eframe::icon_data::from_png_bytes(ICON_PNG).ok().map(|icon| {
                let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
                ctx.load_texture("icon", image, egui::TextureOptions::LINEAR)
            });
        }
        let modal = egui::Modal::new(egui::Id::unique("about")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.vertical_centered(|ui| {
                if let Some(icon) = &self.icon {
                    ui.add(egui::Image::new((icon.id(), egui::vec2(72.0, 72.0))));
                }
                ui.add_space(4.0);
                ui.label(RichText::new("Quick-Serve").strong().size(20.0));
                ui.label(RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).weak());
                ui.add_space(6.0);
                ui.label(env!("CARGO_PKG_DESCRIPTION").trim_start_matches("Quick Serve: "));
                ui.add_space(6.0);
                ui.label(format!("By {}", env!("CARGO_PKG_AUTHORS").replace(':', ", ")));
                ui.label(RichText::new(format!("{} license", env!("CARGO_PKG_LICENSE"))).weak());
                ui.add_space(6.0);
                ui.hyperlink_to("Project page", env!("CARGO_PKG_REPOSITORY"));
                ui.add_space(8.0);
                if ui.button("Close").clicked() {
                    ui.close();
                }
            });
        });
        if modal.should_close() {
            self.show_about = false;
        }
    }

    /// The transfers in progress, if any
    fn transfers_section(&mut self, ui: &mut egui::Ui) {
        let active = transfers::active();
        if active.is_empty() {
            return;
        }
        let dark = ui.visuals().dark_mode;
        ui.label(RichText::new(format!("Transfers · {}", active.len())).strong().size(15.0));
        ui.add_space(2.0);
        egui::ScrollArea::vertical().id_salt("transfers").max_height(110.0).show(ui, |ui| {
            for t in &active {
                ui.horizontal(|ui| {
                    const TAG: f32 = 48.0;
                    const BAR: f32 = 260.0;
                    const RATE: f32 = 90.0;
                    let height = ui.spacing().interact_size.y;
                    let tag = RichText::new(t.protocol.display_name()).monospace().color(protocol_color(&t.protocol, dark));
                    ui.allocate_ui_with_layout(egui::vec2(TAG, height), egui::Layout::left_to_right(egui::Align::Center), |ui| ui.label(tag));

                    // Who and what get the room left
                    let what = if t.upload { format!("{} uploads {}", t.client, t.name) } else { format!("{} gets {}", t.client, t.name) };
                    let spacing = ui.spacing().item_spacing.x * 3.0;
                    let width = (ui.available_width() - BAR - RATE - spacing).max(120.0);
                    ui.allocate_ui_with_layout(egui::vec2(width, height), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_width(width);
                        ui.add(egui::Label::new(RichText::new(&what).monospace()).truncate()).on_hover_text(&what);
                    });

                    let bar = match t.progress() {
                        Some(p) => egui::ProgressBar::new(p).text(format!("{:.0}% of {}", p * 100.0, human_bytes(t.size.unwrap_or(0)))),
                        // Size unknown: how much so far
                        None => egui::ProgressBar::new(0.0).text(human_bytes(t.done)).animate(true),
                    };
                    ui.add(bar.desired_width(BAR));
                    ui.label(RichText::new(format!("{}/s", human_bytes(t.rate() as u64))).weak());
                });
            }
        });
        ui.add_space(6.0);
    }

    fn log_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Log").strong().size(15.0));
            ui.add_space(8.0);

            let level_name = |l: u8| match l {
                1 => "Errors",
                2 => "Warnings",
                3 => "Info",
                _ => "Debug",
            };
            let level = egui::ComboBox::from_id_salt("log_level")
                .selected_text(level_name(self.settings.log_level))
                .width(90.0)
                .show_ui(ui, |ui| {
                    for l in [1u8, 2, 3, 4] {
                        ui.selectable_value(&mut self.settings.log_level, l, level_name(l));
                    }
                })
                .response
                .on_hover_text("Least important messages shown");
            let _ = level.accessible_name("Log level");

            for p in PROTOCOL_LIST {
                let on = &mut self.log_protocols[p.index()];
                let color = protocol_color(p, ui.visuals().dark_mode);
                let text = if *on { RichText::new(p.display_name()).color(color) } else { RichText::new(p.display_name()).weak() };
                let chip = ui.add(egui::Button::selectable(*on, text))
                    .accessible_name(format!("Show {} lines", p.display_name()))
                    .on_hover_text("Show or hide this protocol");
                if chip.clicked() {
                    *on = !*on;
                }
            }
            if ui.add(egui::Button::selectable(self.log_general, "General")).on_hover_text("Messages not about one protocol").clicked() {
                self.log_general = !self.log_general;
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Clear").clicked() {
                    if let Ok(mut logs) = self.logs.lock() {
                        logs.clear();
                    }
                }
                if ui.button("Copy").on_hover_text("Copy the lines shown").clicked() {
                    let text = self.filtered_logs().join("\n");
                    ui.ctx().copy_text(text);
                }
                ui.checkbox(&mut self.settings.auto_scroll, "Follow");
                let _ = ui.add(TextEdit::singleline(&mut self.log_search).hint_text("🔍 Filter").desired_width(140.0))
                    .accessible_name("Filter");
            });
        });
        ui.add_space(4.0);

        let dark = ui.visuals().dark_mode;
        egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(6.0)
            .inner_margin(8.0)
            .show(ui, |ui| {
                let logs = match self.logs.lock() {
                    Ok(l) => l,
                    Err(_) => return,
                };
                let shown: Vec<&LogEntry> = logs.iter().filter(|e| self.log_visible(e)).collect();
                let row_height = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;

                if shown.is_empty() {
                    ui.set_min_height(ui.available_height());
                    ui.centered_and_justified(|ui| {
                        let msg = if logs.is_empty() { "Nothing logged yet. Switch on a server above to start." } else { "No lines match the filters" };
                        ui.label(RichText::new(msg).weak());
                    });
                    return;
                }

                egui::ScrollArea::both()
                    .auto_shrink(false)
                    .stick_to_bottom(self.settings.auto_scroll)
                    .show_rows(ui, row_height, shown.len(), |ui, range| {
                        for e in &shown[range] {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(RichText::new(&e.time).monospace().weak());
                                let (icon, c) = level_style(e.level, ui);
                                ui.label(RichText::new(icon).monospace().color(c));
                                let (tag, tc) = match &e.protocol {
                                    Some(p) => (p.display_name(), protocol_color(p, dark)),
                                    None => ("", ui.visuals().weak_text_color()),
                                };
                                ui.label(RichText::new(format!("{:<4}", tag)).monospace().color(tc));
                                let msg = RichText::new(&e.message).monospace();
                                let msg = match e.level {
                                    Level::Error | Level::Warn => msg.color(c),
                                    Level::Debug | Level::Trace => msg.weak(),
                                    Level::Info => msg,
                                };
                                ui.add(egui::Label::new(msg).extend());
                            });
                        }
                    });
            });
    }

    fn log_visible(&self, e: &LogEntry) -> bool {
        if e.level as u8 > self.settings.log_level {
            return false;
        }
        let protocol_on = match &e.protocol {
            Some(p) => self.log_protocols[p.index()],
            None => self.log_general,
        };
        if !protocol_on {
            return false;
        }
        let needle = self.log_search.trim();
        needle.is_empty() || e.message.to_lowercase().contains(&needle.to_lowercase())
    }

    fn filtered_logs(&self) -> Vec<String> {
        let Ok(logs) = self.logs.lock() else { return vec![] };
        logs.iter()
            .filter(|e| self.log_visible(e))
            .map(|e| format!("{} [{}] {}{}", e.time, e.level,
                e.protocol.as_ref().map(|p| format!("{}: ", p.display_name())).unwrap_or_default(),
                e.message))
            .collect()
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let total = stats::totals();
        self.rate.update(total.bytes_sent + total.bytes_received);
        let running = PROTOCOL_LIST.iter().filter(|p| stats::stats(p).state() == ServerState::Running).count();

        ui.horizontal(|ui| {
            let c = if running > 0 { state_color(ServerState::Running, ui) } else { ui.visuals().weak_text_color() };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 4.0, c);
            ui.label(match running {
                0 => "No server running".to_string(),
                1 => "1 server running".to_string(),
                n => format!("{} servers running", n),
            });
            ui.separator();
            ui.label(format!("{}/s", human_bytes(self.rate.rate as u64))).on_hover_text("Current transfer rate");
            ui.separator();
            ui.label(format!("{} files · {} sent · {} received", total.transfers, human_bytes(total.bytes_sent), human_bytes(total.bytes_received)));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).weak());
            });
        });
    }

    fn handle_input(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::O))) && !self.any_enabled() {
            self.browse();
        }
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Q))) {
            self.quit(&ctx);
        }

        // Folders dropped on the window become the served folder
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if let Some(path) = dropped.first() {
            if self.any_enabled() {
                log::warn!("Stop all servers before changing the folder");
            } else {
                self.set_path(path);
            }
        }
    }

    fn drop_overlay(&self, ui: &mut egui::Ui, rect: egui::Rect) {
        if ui.ctx().input(|i| i.raw.hovered_files.is_empty()) {
            return;
        }
        let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop_overlay")));
        painter.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
        let text = if self.any_enabled() { "Stop all servers to change the folder" } else { "Drop a folder to serve it" };
        painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(22.0), Color32::WHITE);
    }
}

impl eframe::App for UI {
    /// Runs every frame, even while the window is hidden in the tray
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(REFRESH);
        self.sync_with_servers();
        #[cfg(feature = "tray")]
        self.tray_logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let full_rect = ui.max_rect();

        self.handle_input(ui);
        self.close_to_tray(&ui.ctx().clone());

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));

        egui::Panel::bottom("status")
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(10, 6)))
            .show(ui, |ui| self.status_bar(ui));

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(14.0))
            .show(ui, |ui| {
                self.settings_section(ui);
                ui.add_space(10.0);
                self.servers_section(ui);
                ui.add_space(6.0);
                self.transfers_section(ui);
                self.log_section(ui);
            });

        self.about(&ui.ctx().clone());
        self.drop_overlay(ui, full_rect);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.settings);
    }
}

////////////////////////////////////////////////////////////////////////
// Helpers
////////////////////////////////////////////////////////////////////////

/// The last part of a path, shortened to fit on a card
fn short_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if name.chars().count() > 14 {
        format!("{}…", name.chars().take(13).collect::<String>())
    } else {
        name.to_string()
    }
}

fn is_path_separator(c: char) -> bool {
    c == '/' || c == std::path::MAIN_SEPARATOR
}

/// Subfolders of `parent` whose name starts with `prefix`; `listing` keeps
/// the names of the last folder read, so the disk is read once per folder
fn subfolder_suggestions(listing: &mut (String, Vec<String>), parent: &str, prefix: &str) -> Vec<egui::Suggestion> {
    if parent.is_empty() {
        return vec![];
    }
    if listing.0 != parent {
        let mut names: Vec<String> = std::fs::read_dir(parent)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort_by_key(|n| n.to_lowercase());
        *listing = (parent.to_string(), names);
    }
    let prefix_lower = prefix.to_lowercase();
    listing.1
        .iter()
        // Hidden folders only when asked for
        .filter(|n| !n.starts_with('.') || prefix.starts_with('.'))
        .filter(|n| n.to_lowercase().starts_with(&prefix_lower) && n.as_str() != prefix)
        .take(50)
        .map(|n| egui::Suggestion::new(format!("{}{}", n, std::path::MAIN_SEPARATOR)))
        .collect()
}

/// The host numbers of a `FIRST-LAST` DHCP range, given as host numbers
/// (`100-150`) or addresses (`10.0.0.100-10.0.0.150`)
fn parse_pool(range: &str) -> Option<[u8; 2]> {
    let host = |s: &str| -> Option<u8> {
        let s = s.trim();
        s.parse::<u8>().ok().or_else(|| s.parse::<std::net::Ipv4Addr>().ok().map(|ip| ip.octets()[3]))
    };
    let (first, last) = range.split_once('-')?;
    let (first, last) = (host(first)?, host(last)?);
    (1..=254).contains(&first).then_some(())?;
    (first..=254).contains(&last).then_some([first, last])
}

fn file_url(path: &str) -> String {
    let p = std::path::absolute(path.trim()).unwrap_or_else(|_| PathBuf::from(path.trim()));
    format!("file://{}", p.display())
}

fn describe_bind_ip(ip: &str, interfaces: &[LocalAddr]) -> String {
    match ip.parse::<IpAddr>() {
        Ok(addr) if addr.is_unspecified() => "All interfaces".to_string(),
        Ok(addr) => interfaces
            .iter()
            .find(|a| a.ip == addr)
            .map(|a| format!("Interface: {}", a.interface))
            .unwrap_or_else(|| "Custom address".to_string()),
        Err(_) => "Invalid address".to_string(),
    }
}

fn protocol_color(p: &Protocol, dark: bool) -> Color32 {
    match (p, dark) {
        (Protocol::Http, true) => Color32::from_rgb(0x58, 0xa6, 0xff),
        (Protocol::Http, false) => Color32::from_rgb(0x09, 0x69, 0xda),
        (Protocol::Tftp, true) => Color32::from_rgb(0xf0, 0x88, 0x3e),
        (Protocol::Tftp, false) => Color32::from_rgb(0xbc, 0x4c, 0x00),
        (Protocol::Ftp, true) => Color32::from_rgb(0xbc, 0x8c, 0xff),
        (Protocol::Ftp, false) => Color32::from_rgb(0x82, 0x50, 0xdf),
        (Protocol::Dhcp, true) => Color32::from_rgb(0x39, 0xc5, 0xcf),
        (Protocol::Dhcp, false) => Color32::from_rgb(0x1b, 0x7c, 0x83),
        (Protocol::Nfs, true) => Color32::from_rgb(0xf7, 0x78, 0xba),
        (Protocol::Nfs, false) => Color32::from_rgb(0xbf, 0x39, 0x89),
    }
}

fn state_color(state: ServerState, ui: &egui::Ui) -> Color32 {
    let dark = ui.visuals().dark_mode;
    match state {
        ServerState::Running => if dark { Color32::from_rgb(0x3f, 0xb9, 0x50) } else { Color32::from_rgb(0x1a, 0x7f, 0x37) },
        ServerState::Starting => if dark { Color32::from_rgb(0xd2, 0x99, 0x22) } else { Color32::from_rgb(0x9a, 0x67, 0x00) },
        ServerState::Failed => error_color(ui),
        ServerState::Stopped => ui.visuals().weak_text_color(),
    }
}

fn error_color(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(0xf8, 0x51, 0x49) } else { Color32::from_rgb(0xcf, 0x22, 0x2e) }
}

fn level_style(level: Level, ui: &egui::Ui) -> (&'static str, Color32) {
    match level {
        Level::Error => ("✖", error_color(ui)),
        Level::Warn => ("⚠", state_color(ServerState::Starting, ui)),
        Level::Info => ("•", ui.visuals().text_color()),
        Level::Debug | Level::Trace => ("·", ui.visuals().weak_text_color()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pool() {
        assert_eq!(parse_pool("100-150"), Some([100, 150]));
        assert_eq!(parse_pool(" 10.0.0.20 - 10.0.0.30 "), Some([20, 30]));
        assert_eq!(parse_pool("50-50"), Some([50, 50]));
        assert_eq!(parse_pool("150-100"), None, "first after last");
        assert_eq!(parse_pool("0-10"), None, "network address");
        assert_eq!(parse_pool("10-255"), None, "broadcast address");
        assert_eq!(parse_pool("100"), None);
        assert_eq!(parse_pool("a-b"), None);
    }

    #[test]
    fn test_subfolder_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["Firmware", "fonts", "logs", ".hidden"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join("file.txt"), b"").unwrap();
        let parent = format!("{}{}", dir.path().display(), std::path::MAIN_SEPARATOR);
        let sep = std::path::MAIN_SEPARATOR;
        let mut listing = (String::new(), vec![]);
        let names = |s: Vec<egui::Suggestion>| s.into_iter().map(|s| s.insert).collect::<Vec<_>>();

        // Case-insensitive, sorted, folders only
        assert_eq!(names(subfolder_suggestions(&mut listing, &parent, "f")), [format!("Firmware{sep}"), format!("fonts{sep}")]);
        assert_eq!(names(subfolder_suggestions(&mut listing, &parent, "fi")), [format!("Firmware{sep}")]);
        // Hidden folders only when asked for
        assert_eq!(names(subfolder_suggestions(&mut listing, &parent, ".")), [format!(".hidden{sep}")]);
        // A name typed in full is not suggested again
        assert!(subfolder_suggestions(&mut listing, &parent, "logs").is_empty());
        assert!(subfolder_suggestions(&mut listing, "/no/such/folder/", "a").is_empty());
    }
}
