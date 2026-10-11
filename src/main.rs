#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

use app::FitMergeApp;
use eframe::egui;

fn load_app_icon() -> egui::IconData {
    let bytes = include_bytes!("../assets/GlueMyRide.ico");
    let img = image::load_from_memory(bytes)
        .expect("GlueMyRide.ico konnte nicht geladen werden")
        .into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

fn main() -> eframe::Result<()> {
    let icon = load_app_icon();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 820.0])
            .with_min_inner_size([800.0, 600.0])
            .with_title("GlueMyRide")
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(
        "GlueMyRide",
        options,
        Box::new(|cc| Ok(Box::new(FitMergeApp::new(cc)))),
    )
}
