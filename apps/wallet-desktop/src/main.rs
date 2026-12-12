//! Pearlite Wallet: a native, offline-first desktop wallet for PRLT.
//!
//! Pure Rust window via egui/eframe (no webview, no WebKit). All financial
//! logic is in the `wallet` crate, all networking happens on a background
//! thread, and the app works without a node for keys.

mod app;
mod config;
mod model;
mod net;
mod screens;
mod theme;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Pearlite Wallet")
            .with_inner_size([1000.0, 720.0])
            .with_min_inner_size([820.0, 560.0])
            .with_app_id("pearlite-wallet"),
        ..Default::default()
    };
    eframe::run_native(
        "Pearlite Wallet",
        options,
        Box::new(|cc| Ok(Box::new(app::WalletApp::new(cc)?))),
    )
}
