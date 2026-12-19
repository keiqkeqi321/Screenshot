#![windows_subsystem = "windows"]

mod capture;
mod edit;
mod native;
mod panel;
mod pin;
mod settings;
mod toolbar;

fn main() {
    panel::run();
}
