#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod config;
mod dsp;
mod engine;
mod hid;
mod opus;
mod protocol;
mod ui;
mod usb_audio;

use eframe::egui::Vec2;

fn main() -> eframe::Result<()> {
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("DualSense BT Audio")
        .with_inner_size(Vec2::new(490.0, 620.0))
        .with_min_inner_size(Vec2::new(440.0, 560.0));

    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "DualSense BT Audio",
        options,
        Box::new(|cc| Ok(Box::new(ui::DualSenseApp::new(cc)))),
    )
}
