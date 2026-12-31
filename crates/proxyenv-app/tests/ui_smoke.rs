//! Public entry signature smoke test for `ui.rs` (never invokes `run_app` or opens a window).

#[test]
fn run_app_has_frozen_signature() {
    let entry: fn() = proxyenv_app::ui::run_app;
    let _ = entry;
}
