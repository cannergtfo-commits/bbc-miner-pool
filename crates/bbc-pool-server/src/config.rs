//! Pool server configuration.

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Runtime configuration.
#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Loopback node RPC.
    #[serde(default = "default_rpc")]
    pub rpc_url: String,
    /// SSE events URL.
    #[serde(default = "default_events")]
    pub events_url: String,
    /// Pool coinbase / payout address (`bbc1…`).
    pub payout_address: String,
    /// Stratum bind.
    #[serde(default = "default_stratum")]
    pub stratum_bind: String,
    /// Stats HTTP bind.
    #[serde(default = "default_stats")]
    pub stats_bind: String,
    /// SQLite path.
    #[serde(default = "default_db")]
    pub db_path: PathBuf,
    /// Optional TLS cert PEM.
    pub tls_cert: Option<PathBuf>,
    /// Optional TLS key PEM.
    pub tls_key: Option<PathBuf>,
    /// Minimum payable balance (base units, decimal string).
    #[serde(default = "default_threshold")]
    pub payout_threshold: String,
    /// Dry-run payouts (do not broadcast).
    #[serde(default = "default_true")]
    pub dry_run_payouts: bool,
    /// Starting share difficulty.
    #[serde(default = "default_diff")]
    pub start_difficulty: u64,
    /// Target accepted shares per worker per minute (vardiff).
    #[serde(default = "default_vardiff")]
    pub vardiff_shares_per_min: u64,
    /// PPLNS window in shares.
    #[serde(default = "default_window")]
    pub pplns_window: u64,
    /// Deployed payout contract (`bbc1…`), if any.
    pub payout_contract: Option<String>,
    /// Key file for live payouts (never logged).
    pub payout_key_file: Option<PathBuf>,
    /// Fallback poll interval when SSE is down (ms).
    #[serde(default = "default_poll")]
    pub poll_ms: u64,
}

fn default_rpc() -> String {
    "http://127.0.0.1:8645/rpc".into()
}
fn default_events() -> String {
    "http://127.0.0.1:8645/v1/events".into()
}
fn default_stratum() -> String {
    "0.0.0.0:3333".into()
}
fn default_stats() -> String {
    "127.0.0.1:8080".into()
}
fn default_db() -> PathBuf {
    PathBuf::from("pool.sqlite")
}
fn default_threshold() -> String {
    "1000000000000000".into()
}
fn default_true() -> bool {
    true
}
fn default_diff() -> u64 {
    1
}
fn default_vardiff() -> u64 {
    12
}
fn default_window() -> u64 {
    2_000
}
fn default_poll() -> u64 {
    2_000
}

impl Config {
    /// Load TOML.
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("read config: {e}"))?;
        toml::from_str(&raw).map_err(|e| format!("parse config: {e}"))
    }
}
