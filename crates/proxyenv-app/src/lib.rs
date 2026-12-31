//! ProxyEnv Windows desktop app (Rust + GPUI Kit).
//!
//! FROZEN MODULE BOUNDARY (owned by main session):
//! - Do NOT edit `lib.rs`, `main.rs`, `Cargo.toml`, `build.rs` from task agents.

pub mod controller;
pub mod native;
pub mod single_instance;
pub mod tray;
pub mod ui;

pub fn run() {
    ui::run_app();
}
