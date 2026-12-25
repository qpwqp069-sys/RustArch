#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, IconData};
use rustfs_mimalloc::MiMalloc;

mod config;
mod engine;
mod ui;
mod updater;
mod win;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const APP_ICON_BYTES: &[u8] = include_bytes!("../app_icon.ico");
pub(crate) const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const GITHUB_LATEST_API: &str =
    "https://api.github.com/repos/qpwqp069-sys/RustArch/releases/latest";
pub(crate) const GITHUB_RELEASES_URL: &str =
    "https://github.com/qpwqp069-sys/RustArch/releases";
pub(crate) const CANCELLED_MARKER: &str = "__RUSTARCH_CANCELLED__";
pub(crate) const PASSWORD_REQUIRED_MARKER: &str = "__RUSTARCH_PASSWORD_REQUIRED__";
pub(crate) const BAD_PASSWORD_MARKER: &str = "__RUSTARCH_BAD_PASSWORD__";
pub(crate) const ZIP64_THRESHOLD_BYTES: u64 = 3_800_000_000;
pub(crate) const ZIP_PARALLEL_MAX_FILE_SIZE: u64 = 32 * 1024 * 1024;
pub(crate) const ZIP_PARALLEL_BATCH_BYTES: u64 = 128 * 1024 * 1024;

fn main() -> eframe::Result<()> {
    let initial_paths: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("RustArch — Быстрый архиватор")
        .with_inner_size([760.0_f32, 725.0_f32])
        .with_min_inner_size([630.0_f32, 600.0_f32])
        .with_drag_and_drop(true);

    if let Some(icon) = load_embedded_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "RustArch — Быстрый архиватор",
        options,
        Box::new(move |cc| Ok(Box::new(ui::ArchiverApp::new(cc, initial_paths)))),
    )
}

fn load_embedded_icon() -> Option<IconData> {
    let icon_dir = ico::IconDir::read(Cursor::new(APP_ICON_BYTES)).ok()?;
    let entry = icon_dir
        .entries()
        .iter()
        .max_by_key(|e| e.width() * e.height())?;
    let image = entry.decode().ok()?;
    Some(IconData {
        rgba: image.rgba_data().to_vec(),
        width: image.width(),
        height: image.height(),
    })
}
