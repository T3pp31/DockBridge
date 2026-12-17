#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;
mod backend;
mod data;
mod platform;
mod update;

fn main() -> eframe::Result<()> {
    app::run()
}
