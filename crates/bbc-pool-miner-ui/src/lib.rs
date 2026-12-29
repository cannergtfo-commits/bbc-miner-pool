//! BBC pool miner app: loopback web UI matching `bbc-miner-ui`.

pub mod server;
pub mod settings;
pub mod theme;

/// Version shown in the UI.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
