//! BBC Stratum pool miner library: backends, session engine, and live telemetry.
//!
//! The CLI binary and the desktop pool-miner UI both drive [`engine::run_session`].
//! GPU kernels from `bbc-miner-gpu` plug in through [`backend::MineBackend`].

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::arithmetic_side_effects
    )
)]

pub mod backend;
pub mod engine;
pub mod tls;

pub use backend::{CpuBackend, GpuBackendStub, MineBackend, backend_from_name};
pub use engine::Telemetry;
pub use engine::{
    DEFAULT_BATCH, DEFAULT_POOL, MinerConfig, MinerEvent, MinerSnapshot, SessionControl,
    clean_text, run_session, sanitize_worker, validate_payout_address, validate_pool_addr,
};
