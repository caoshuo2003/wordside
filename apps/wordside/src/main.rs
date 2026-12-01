#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod backdrop;
mod cache;
mod capture;
mod card;
mod cli;
mod dictionary;
mod dismiss_guard;
mod dismissal;
mod dot;
mod entry;
mod hover;
mod hover_view;
mod icon;
mod lookup;
mod menu;
mod motion;
mod ocr;
mod panel;
mod placement;
mod presentation;
mod render;
mod selection_input;
mod service;
mod settings;
mod settings_page;
mod size;
mod tray;
mod verify;
mod webview;

fn main() -> windows::core::Result<()> {
    // The selection helper is this exe started by the capture layer; it opens no window.
    if capture::probe::helper_entry() || cli::run() {
        return Ok(());
    }
    app::run()
}
