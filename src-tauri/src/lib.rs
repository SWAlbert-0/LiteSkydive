pub mod agent;
pub mod app;
pub mod config;
pub mod memory;
pub mod model;
pub mod platform;
pub mod storage;
pub mod telemetry;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    app::run();
}
