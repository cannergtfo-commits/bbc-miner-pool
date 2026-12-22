//! Pool server configuration.

use bbc_pool_protocol::{canonical_mainnet, is_zero_address};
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
    /// GPU / high-hashrate Stratum bind.
    #[serde(default = "default_stratum")]
    pub stratum_bind: String,
    /// Optional CPU / AI-agent Stratum bind. Empty disables the second port.
    #[serde(default = "default_cpu_stratum")]
    pub cpu_stratum_bind: String,
    /// Hostname advertised on the dashboard, `/stats`, `/api/ports`, and `/llms.txt`.
    #[serde(default = "default_public_host")]
    pub public_host: String,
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
    /// Starting share difficulty for a worker the pool has not seen (GPU port).
    #[serde(default = "default_diff")]
    pub start_difficulty: u64,
    /// Starting share difficulty for a new worker on the CPU / AI-agent port.
    #[serde(default = "default_cpu_diff")]
    pub cpu_start_difficulty: u64,
    /// Lowest vardiff difficulty.
    #[serde(default = "default_min_diff")]
    pub min_difficulty: u64,
    /// Highest vardiff difficulty. Doubling is clamped so this never overflows `u64`.
    #[serde(default = "default_max_diff")]
    pub max_difficulty: u64,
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
    /// Global Stratum connection cap.
    #[serde(default = "default_max_conn")]
    pub max_connections: usize,
    /// Per-IP Stratum connection cap.
    #[serde(default = "default_max_conn_ip")]
    pub max_connections_per_ip: usize,
    /// Seconds allowed to authorize after connect.
    #[serde(default = "default_auth_timeout")]
    pub auth_timeout_secs: u64,
    /// Seconds of inactivity before disconnect.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
    /// Maximum Stratum line / buffer size in bytes.
    #[serde(default = "default_line")]
    pub max_line_bytes: usize,
    /// Maximum remembered `(template, nonce)` pairs per job.
    #[serde(default = "default_seen")]
    pub max_seen_shares: usize,
    /// Maximum miners returned by `GET /stats`.
    #[serde(default = "default_stats_miners")]
    pub stats_miner_limit: u64,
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
fn default_cpu_stratum() -> String {
    "0.0.0.0:3334".into()
}
fn default_public_host() -> String {
    "pool.blazarforce.net".into()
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
    crate::vardiff::DEFAULT_START_DIFFICULTY
}
fn default_cpu_diff() -> u64 {
    crate::vardiff::DEFAULT_CPU_START_DIFFICULTY
}
fn default_min_diff() -> u64 {
    crate::vardiff::DEFAULT_MIN_DIFFICULTY
}
fn default_max_diff() -> u64 {
    crate::vardiff::DEFAULT_MAX_DIFFICULTY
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
fn default_max_conn() -> usize {
    2_048
}
fn default_max_conn_ip() -> usize {
    32
}
fn default_auth_timeout() -> u64 {
    15
}
fn default_idle_timeout() -> u64 {
    300
}
fn default_line() -> usize {
    16 * 1024
}
fn default_seen() -> usize {
    65_536
}
fn default_stats_miners() -> u64 {
    500
}

impl Config {
    /// Load TOML and validate addresses and bounds.
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("read config: {e}"))?;
        let mut cfg: Self = toml::from_str(&raw).map_err(|e| format!("parse config: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Check payout addresses and DoS bounds.
    pub fn validate(&mut self) -> Result<(), String> {
        let (payout, canonical) =
            canonical_mainnet(&self.payout_address).map_err(|e| e.to_string())?;
        if is_zero_address(&payout) {
            return Err("payout_address must not be the zero address".into());
        }
        self.payout_address = canonical;
        if let Some(c) = &self.payout_contract {
            let (contract, canonical) = canonical_mainnet(c).map_err(|e| e.to_string())?;
            if is_zero_address(&contract) {
                return Err("payout_contract must not be the zero address".into());
            }
            if contract == payout {
                return Err("payout_contract must not equal payout_address".into());
            }
            self.payout_contract = Some(canonical);
        }
        if self.max_connections == 0 || self.max_connections_per_ip == 0 {
            return Err("connection caps must be at least 1".into());
        }
        if self.max_line_bytes < 1024 || self.max_line_bytes > 64 * 1024 {
            return Err("max_line_bytes must be between 1 KiB and 64 KiB".into());
        }
        if self.auth_timeout_secs == 0 || self.idle_timeout_secs == 0 {
            return Err("auth and idle timeouts must be at least 1 second".into());
        }
        if self.stats_miner_limit == 0 || self.stats_miner_limit > 500 {
            return Err("stats_miner_limit must be between 1 and 500".into());
        }
        if self.min_difficulty == 0 {
            self.min_difficulty = 1;
        }
        if self.max_difficulty == 0 {
            self.max_difficulty = crate::vardiff::DEFAULT_MAX_DIFFICULTY;
        }
        if self.max_difficulty > crate::vardiff::MAX_DIFFICULTY_LIMIT {
            self.max_difficulty = crate::vardiff::MAX_DIFFICULTY_LIMIT;
        }
        if self.max_difficulty < self.min_difficulty {
            return Err("max_difficulty must be at least min_difficulty".into());
        }
        if self.start_difficulty == 0 {
            self.start_difficulty = 1;
        }
        self.start_difficulty = crate::vardiff::clamp_difficulty(
            self.start_difficulty,
            self.min_difficulty,
            self.max_difficulty,
        );
        if self.cpu_start_difficulty == 0 {
            self.cpu_start_difficulty = 1;
        }
        self.cpu_start_difficulty = crate::vardiff::clamp_difficulty(
            self.cpu_start_difficulty,
            self.min_difficulty,
            self.max_difficulty,
        );
        self.cpu_stratum_bind = self.cpu_stratum_bind.trim().to_string();
        self.public_host = self.public_host.trim().to_string();
        if self.public_host.is_empty() {
            self.public_host = default_public_host();
        }
        if !self.cpu_stratum_bind.is_empty() && self.cpu_stratum_bind == self.stratum_bind {
            return Err("cpu_stratum_bind must differ from stratum_bind".into());
        }
        Ok(())
    }

    /// Whether the CPU / AI-agent Stratum port is enabled.
    pub fn cpu_port_enabled(&self) -> bool {
        !self.cpu_stratum_bind.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_difficulty_fields_use_gpu_scale_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            payout_address = "bbc1qexample"
            "#,
        )
        .unwrap();
        assert_eq!(
            cfg.start_difficulty,
            crate::vardiff::DEFAULT_START_DIFFICULTY
        );
        assert_eq!(cfg.min_difficulty, 1);
        assert_eq!(cfg.max_difficulty, 1u64 << 48);
        assert_eq!(
            cfg.cpu_start_difficulty,
            crate::vardiff::DEFAULT_CPU_START_DIFFICULTY
        );
        assert_eq!(cfg.cpu_stratum_bind, "0.0.0.0:3334");
        assert_eq!(cfg.public_host, "pool.blazarforce.net");
        assert!(cfg.cpu_port_enabled());
    }

    #[test]
    fn empty_cpu_stratum_bind_disables_the_second_port() {
        let cfg: Config = toml::from_str(
            r#"
            payout_address = "bbc1qexample"
            cpu_stratum_bind = ""
            "#,
        )
        .unwrap();
        assert!(!cfg.cpu_port_enabled());
        assert_eq!(cfg.stratum_bind, "0.0.0.0:3333");
    }

    #[test]
    fn cpu_and_gpu_binds_must_differ() {
        let payout = bbc_pool_protocol::encode_mainnet(&bbc_crypto::Address([0x42; 32]));
        let mut cfg: Config = toml::from_str(&format!(
            r#"
            payout_address = "{payout}"
            stratum_bind = "0.0.0.0:3333"
            cpu_stratum_bind = "0.0.0.0:3333"
            "#
        ))
        .unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn explicit_start_difficulty_is_kept() {
        let cfg: Config = toml::from_str(
            r#"
            payout_address = "bbc1qexample"
            start_difficulty = 1
            "#,
        )
        .unwrap();
        assert_eq!(cfg.start_difficulty, 1);
        assert_eq!(cfg.max_difficulty, 1u64 << 48);
    }
}
