#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Launch the native KovaaK's Scenario Tracker desktop application.

use kovaaks_tracker::eval::try_run_cli;
use kovaaks_tracker::logging::init_logging;
use kovaaks_tracker::paths::resolve_data_dir;
use kovaaks_tracker::ui::KovaaksApp;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let data_dir = resolve_data_dir();
    if let Some(exit_code) = try_run_cli(&args, &data_dir) {
        std::process::exit(exit_code);
    }

    let debug = args.iter().any(|a| a == "--debug" || a == "-d")
        || std::env::var("KOVAAKS_DEBUG").is_ok_and(|v| v == "1");
    init_logging(&data_dir, debug);

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("KovaaK's Scenario Tracker")
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([800.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "KovaaK's Scenario Tracker",
        native_options,
        Box::new(|cc| Ok(Box::new(KovaaksApp::new(cc)))),
    )
}
