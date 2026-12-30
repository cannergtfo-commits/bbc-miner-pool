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

pub mod amount;
pub mod backend;
pub mod engine;
pub mod tls;
pub mod usage;
pub mod wallet;
pub mod wallet_rpc;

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
pub use usage::{
    DEFAULT_USAGE, MAX_USAGE, MIN_USAGE, MinerPrefs, PRESET_10, PRESET_25, PRESET_50, PRESET_80,
    PRESET_BALANCED, PRESET_FULL, PRESET_LIGHT, clamp_usage, default_data_dir, idle_after_work,
    load_prefs, parse_usage, prefs_path, save_prefs, scaled_cpu_batch, scaled_gpu_batch,
};
