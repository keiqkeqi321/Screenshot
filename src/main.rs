#![windows_subsystem = "windows"]

mod capture;
mod edit;
mod native;
mod ocr;
mod panel;
mod pin;
mod settings;
mod toolbar;
mod tray;

fn main() {
    panel::run();
}
