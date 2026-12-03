//! `labuh-gui` — one window, device details on sight.
//!
//! Hides the console window on Windows; harmless elsewhere.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod grid;
mod worker;

use std::time::Instant;

use eframe::egui;
use labuh_core::importer::ImportOptions;

fn main() -> eframe::Result {
    // Taken first, so the startup measurement covers everything this process
    // does rather than everything after setup.
    let started = Instant::now();

    // Measurement hooks. Off unless asked for, so they cost nothing normally.
    let measure_startup = std::env::var_os("LABUH_MEASURE_STARTUP").is_some();
    let run_seconds = std::env::var("LABUH_RUN_SECONDS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());

    // Same default as the CLI, so both front ends look at one archive.
    let archive = std::env::var_os("LABUH_ARCHIVE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Foto")))
        .unwrap_or_else(|| std::path::PathBuf::from("Foto"));
    let import_options = ImportOptions::new(archive);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Labuh")
            .with_inner_size([980.0, 640.0])
            .with_min_inner_size([720.0, 480.0])
            // Must match StartupWMClass in packaging/labuh.desktop. On
            // Wayland this is how the compositor finds the .desktop entry,
            // and therefore the icon: a window with no app id has no icon,
            // whatever is bundled into the binary.
            .with_app_id("labuh")
            // eframe draws its own icon otherwise, which would mean decoding a
            // PNG before the first frame. M5 adds a real one.
            .with_icon(egui::IconData::default()),
        ..Default::default()
    };

    eframe::run_native(
        "Labuh",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::LabuhApp::new(
                &cc.egui_ctx,
                import_options,
                started,
                measure_startup,
                run_seconds,
            )))
        }),
    )
}
