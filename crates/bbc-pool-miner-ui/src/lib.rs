//! BBC pool miner app: loopback web UI matching `bbc-miner-ui`.

pub mod chain;
pub mod qr;
pub mod server;
pub mod settings;
pub mod theme;
pub mod wallet_panel;

/// Version shown in the UI.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
