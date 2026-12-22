//! BBC Stratum pool miner library: backends, session engine, and live telemetry.
//!
//! The CLI binary and the desktop pool-miner UI both drive [`engine::run_session`].
//! OpenCL ProgPoW 0.9.4 mining comes from `bbc-miner-gpu` (the same kernel generator the
//! chain miner uses) through [`backend::MineBackend`].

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

pub use backend::{
    CpuBackend, GpuInventory, MineBackend, backend_from_name, gpu_inventory, nonce_in_range,
};
pub use bbc_miner_gpu::host::{DLL_HARDEN_FAILED, harden_dll_search};
pub use engine::Telemetry;
pub use engine::{
    DEFAULT_BATCH, DEFAULT_CPU_POOL, DEFAULT_POOL, MinerConfig, MinerEvent, MinerSnapshot,
    SessionControl, SessionRuntime, clean_text, run_session, sanitize_worker,
    validate_payout_address, validate_pool_addr,
};
