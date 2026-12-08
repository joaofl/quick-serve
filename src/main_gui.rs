#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // hide console window on Windows in release

use log::LevelFilter;
use std::process::exit;
use std::time::Duration;

use quick_serve::utils::logger::*;
use quick_serve::*;

use clap::Parser;

use quick_serve::ui::window::*;


#[tokio::main]
async fn main() {
    let cli_args = Cli::parse();

    let log_level = MyLogger::level_for_verbosity(cli_args.verbose);
    let logger = MyLogger::new(log_level, !cli_args.headless);
    let logs = logger.logs.clone().unwrap_or_default();
    log::set_boxed_logger(Box::new(logger)).unwrap();
    log::set_max_level(LevelFilter::Trace);

    // Define the channel used to control the servers
    let channel: DefaultChannel<CommandMsg> = Default::default();
    server_starter_receiver(&channel);
    setup_ctrlc_handler(channel.sender.clone());

    if cli_args.headless {
        // Blocks until it is time to exit, then exits
        server_starter_sender(&cli_args, &channel);
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Quick-Serve")
        .with_app_id("quick-serve")
        .with_inner_size([1120.0, 760.0])
        .with_min_inner_size([640.0, 520.0]);
    match eframe::icon_data::from_png_bytes(include_bytes!("../media/icon.png")) {
        Ok(icon) => viewport = viewport.with_icon(icon),
        Err(e) => log::warn!("Cannot load the window icon: {}", e),
    }
    let options = eframe::NativeOptions {
        viewport,
        // Where the settings are kept, instead of the user's data folder
        persistence_path: std::env::var_os("QUICK_SERVE_SETTINGS").map(Into::into),
        ..Default::default()
    };

    let sender = channel.sender.clone();
    if let Err(e) = eframe::run_native(
        "Quick-Serve",
        options,
        Box::new(move |cc| {
            let ui = UI::new(cc, sender, logs, &cli_args);
            #[cfg(feature = "tray")]
            let ui = ui.with_tray(quick_serve::ui::tray::Tray::new(&cc.egui_ctx));
            Ok(Box::new(ui))
        }),
    ) {
        eprintln!("Failed to open the window: {}", e);
        eprintln!("Use --headless to run without a window");
        exit(1);
    }

    // The window was closed: stop the servers and say what was served
    stop_all(&channel.sender);
    wait_until_stopped(Duration::from_secs(8));
    log_summary();
    exit(0);
}
