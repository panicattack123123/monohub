#![windows_subsystem = "windows"]

mod catalog;
mod github;
mod i18n;
mod tray;
mod ui;
mod win_api;

use std::sync::Arc;

use eframe::egui;
use ui::{MonohubApp, POPOVER_HEIGHT, POPOVER_WIDTH};
use win_api::SingleInstanceGuard;

fn main() -> eframe::Result<()> {
    mono_core::updater::cleanup_old_update_files();
    mono_core::win::enable_per_monitor_dpi();
    let _ = win_api::reconcile_self_autostart_and_old_hub();

    // Keep exact legacy mutex/event names for zero-migration compatibility.
    let guard = match SingleInstanceGuard::acquire(
        "Local\\monohub_single_instance_mutex",
        "Local\\monohub_show_event",
    ) {
        Some(g) => g,
        None => return Ok(()),
    };

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    let app_icon = Arc::new(egui::IconData {
        rgba: include_bytes!("../assets/icon_64.rgba").to_vec(),
        width: 64,
        height: 64,
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mono.")
            .with_icon(app_icon)
            .with_inner_size([POPOVER_WIDTH, POPOVER_HEIGHT])
            .with_min_inner_size([POPOVER_WIDTH, POPOVER_HEIGHT])
            .with_max_inner_size([POPOVER_WIDTH, POPOVER_HEIGHT])
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(false)
            .with_taskbar(false)
            .with_active(!start_minimized)
            .with_visible(false),
        ..Default::default()
    };

    eframe::run_native(
        "mono.",
        options,
        Box::new(move |cc| Ok(Box::new(MonohubApp::new(cc, guard, start_minimized)))),
    )
}
