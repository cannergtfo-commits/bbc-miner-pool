//! BBC pool miner app: loopback web UI matching `bbc-miner-ui`.

mod opencl;
pub mod server;
pub mod settings;

/// Version shown in the UI.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
