//! The icon in the system tray: it says what is being served, and brings the
//! window back after it was closed while serving.
//!
//! On Linux it talks StatusNotifierItem over D-Bus (KDE, and GNOME with the
//! AppIndicator extension, ...), with no GTK needed.

use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// What was asked from the tray
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    StopAll,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    stop_all: MenuItem,
    actions: Receiver<TrayAction>,
    shown: String,
}

impl Tray {
    /// Puts the icon in the tray, if there is one. Its events wake the
    /// window up, even when hidden.
    pub fn new(ctx: &egui::Context) -> Option<Tray> {
        if !host_available() {
            log::info!("No system tray found: closing the window will quit");
            return None;
        }

        let status = MenuItem::new("Nothing served", false, None);
        let show = MenuItem::new("Show the window", true, None);
        let stop_all = MenuItem::new("Stop all servers", false, None);
        let quit = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        let built = menu.append_items(&[&status, &PredefinedMenuItem::separator(), &show, &stop_all, &PredefinedMenuItem::separator(), &quit]);
        if let Err(e) = built {
            log::warn!("Cannot make the tray menu: {}", e);
            return None;
        }

        let icon = match eframe::icon_data::from_png_bytes(include_bytes!("../../media/icon.png"))
            .map_err(|e| e.to_string())
            .and_then(|i| tray_icon::Icon::from_rgba(i.rgba, i.width, i.height).map_err(|e| e.to_string()))
        {
            Ok(icon) => icon,
            Err(e) => {
                log::warn!("Cannot load the tray icon: {}", e);
                return None;
            }
        };

        let (tx, actions) = channel();
        let ids = (show.id().clone(), stop_all.id().clone(), quit.id().clone());
        let (menu_tx, menu_ctx) = (tx.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let action = if event.id == ids.0 {
                TrayAction::Show
            } else if event.id == ids.1 {
                TrayAction::StopAll
            } else if event.id == ids.2 {
                TrayAction::Quit
            } else {
                return;
            };
            let _ = menu_tx.send(action);
            menu_ctx.request_repaint();
        })));
        let click_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            // A click on the icon itself brings the window
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                let _ = tx.send(TrayAction::Show);
                click_ctx.request_repaint();
            }
        }));

        let icon = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("quick-serve")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build();
        match icon {
            Ok(icon) => Some(Tray { icon, status, stop_all, actions, shown: String::new() }),
            Err(e) => {
                log::warn!("Cannot put an icon in the system tray: {}", e);
                None
            }
        }
    }

    /// What was asked since the last call
    pub fn actions(&self) -> Vec<TrayAction> {
        self.actions.try_iter().collect()
    }

    /// Says what is being served, e.g. "Serving HTTP, TFTP"
    pub fn set_serving(&mut self, running: &[&str]) {
        let text = if running.is_empty() { "Nothing served".to_string() } else { format!("Serving {}", running.join(", ")) };
        if text == self.shown {
            return;
        }
        let _ = self.icon.set_tooltip(Some(format!("quick-serve: {}", text)));
        self.status.set_text(&text);
        self.stop_all.set_enabled(!running.is_empty());
        self.shown = text;
    }
}

/// Whether something shows tray icons
#[cfg(target_os = "linux")]
fn host_available() -> bool {
    // Asked on its own thread: this may run inside an async runtime
    std::thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().ok()?;
        runtime.block_on(async {
            let ask = async {
                let connection = zbus::Connection::session().await.ok()?;
                let dbus = zbus::fdo::DBusProxy::new(&connection).await.ok()?;
                let name = zbus::names::BusName::try_from("org.kde.StatusNotifierWatcher").ok()?;
                dbus.name_has_owner(name).await.ok()
            };
            tokio::time::timeout(std::time::Duration::from_secs(3), ask).await.ok().flatten()
        })
    })
    .join()
    .ok()
    .flatten()
    .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn host_available() -> bool {
    true
}
