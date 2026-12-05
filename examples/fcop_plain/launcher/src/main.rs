//! fcop_plain's launcher: the framework's launcher with egui's own look (`launcher::Plain`).
//! A game draws its own (template/launcher/src/look.rs). Next to fcop_plain's program:
//! `cargo build --release -p fcop_plain -p fcop_plain_launcher`.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> launcher::eframe::Result {
    let mut l = launcher::Launcher::new(&fcop_plain::GAME, launcher::Plain, "fcop_plain");
    l.version = env!("CARGO_PKG_VERSION");
    launcher::run(l)
}
