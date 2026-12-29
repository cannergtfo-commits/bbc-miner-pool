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
    /// SQLite path. Relative paths are resolved against [`Self::state_dir`] when set.
    #[serde(default = "default_db")]
    pub db_path: PathBuf,
    /// Instance state directory. Relative `db_path` values join this directory.
    pub state_dir: Option<PathBuf>,
    /// Dashboard and API display name.
    #[serde(default = "default_pool_name")]
    pub pool_name: String,
    /// Dashboard subtitle.
    #[serde(default = "default_pool_tagline")]
    pub pool_tagline: String,
    /// Optional Stratum user prefix (`namespace.bbc1….worker`). Empty keeps today's form.
    #[serde(default)]
    pub worker_namespace: String,
    /// Public HTTPS origin for this instance (`https://pool2.example`). Empty derives from `public_host`.
    #[serde(default)]
    pub public_url: String,
    /// Explorer origin used in operator docs and stats (`https://explorer.example`).
    #[serde(default = "default_explorer")]
    pub explorer_url: String,
    /// Pool fee in basis points. Default 0 keeps the existing pool at 0%.
    #[serde(default)]
    pub pool_fee_bps: u16,
    /// Address that receives the pool fee. Defaults to `payout_address`.
    pub fee_address: Option<String>,
    /// Encrypted BBCKEYS1 payout keystore (never logged). Alternative to `payout_key_file`.
    pub payout_keystore: Option<PathBuf>,
    /// Password file for `payout_keystore` (mode 0600, never logged).
    pub payout_password_file: Option<PathBuf>,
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
fn default_pool_name() -> String {
    "BBC Pool".into()
}
fn default_pool_tagline() -> String {
    "Blazar Bot Chain".into()
}
fn default_explorer() -> String {
    "https://explorer.blazarforce.net".into()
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
        self.pool_name = self.pool_name.trim().to_string();
        if self.pool_name.is_empty() {
            self.pool_name = default_pool_name();
        }
        self.pool_tagline = self.pool_tagline.trim().to_string();
        if self.pool_tagline.is_empty() {
            self.pool_tagline = default_pool_tagline();
        }
        self.worker_namespace = self.worker_namespace.trim().to_string();
        if !self.worker_namespace.is_empty()
            && (self.worker_namespace.len() > 32
                || !self
                    .worker_namespace
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            return Err("worker_namespace must be 1–32 letters, digits, '-' or '_'".into());
        }
        self.public_url = self.public_url.trim().trim_end_matches('/').to_string();
        if self.public_url.is_empty() {
            self.public_url = format!("https://{}", self.public_host);
        }
        self.explorer_url = self.explorer_url.trim().trim_end_matches('/').to_string();
        if self.explorer_url.is_empty() {
            self.explorer_url = default_explorer();
        }
        if self.pool_fee_bps > crate::fee::MAX_FEE_BPS {
            return Err(format!(
                "pool_fee_bps must be between 0 and {}",
                crate::fee::MAX_FEE_BPS
            ));
        }
        let fee_raw = self
            .fee_address
            .clone()
            .unwrap_or_else(|| self.payout_address.clone());
        let (fee_addr, fee_canonical) =
            canonical_mainnet(&fee_raw).map_err(|e| format!("fee_address: {e}"))?;
        if is_zero_address(&fee_addr) {
            return Err("fee_address must not be the zero address".into());
        }
        self.fee_address = Some(fee_canonical);
        if self.payout_key_file.is_some() && self.payout_keystore.is_some() {
            return Err("set payout_key_file or payout_keystore, not both".into());
        }
        if self.payout_keystore.is_some() && self.payout_password_file.is_none() {
            return Err("payout_keystore needs payout_password_file".into());
        }
        if let Some(dir) = &self.state_dir
            && self.db_path.is_relative()
        {
            self.db_path = dir.join(&self.db_path);
        }
        Ok(())
    }

    /// Canonical fee recipient (always set after [`Self::validate`]).
    pub fn fee_recipient(&self) -> &str {
        self.fee_address
            .as_deref()
            .unwrap_or(self.payout_address.as_str())
    }

    /// Whether live payouts have a configured signing key.
    pub fn has_payout_key(&self) -> bool {
        self.payout_key_file.is_some() || self.payout_keystore.is_some()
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
        assert_eq!(cfg.pool_fee_bps, 0);
        assert_eq!(cfg.pool_name, "BBC Pool");
        assert!(cfg.worker_namespace.is_empty());
    }

    #[test]
    fn two_instance_configs_do_not_share_identity() {
        let a = bbc_pool_protocol::encode_mainnet(&bbc_crypto::Address([0x11; 32]));
        let b = bbc_pool_protocol::encode_mainnet(&bbc_crypto::Address([0x22; 32]));
        let ca = bbc_pool_protocol::encode_mainnet(&bbc_crypto::Address([0x33; 32]));
        let cb = bbc_pool_protocol::encode_mainnet(&bbc_crypto::Address([0x44; 32]));
        let mut one: Config = toml::from_str(&format!(
            r#"
            payout_address = "{a}"
            payout_contract = "{ca}"
            db_path = "pool-a.sqlite"
            stratum_bind = "0.0.0.0:3333"
            cpu_stratum_bind = "0.0.0.0:3334"
            stats_bind = "127.0.0.1:8080"
            public_host = "pool.blazarforce.net"
            "#
        ))
        .unwrap();
        let mut two: Config = toml::from_str(&format!(
            r#"
            payout_address = "{b}"
            payout_contract = "{cb}"
            state_dir = "/var/lib/bbc-pool2"
            db_path = "pool.sqlite"
            stratum_bind = "0.0.0.0:3335"
            cpu_stratum_bind = "0.0.0.0:3336"
            stats_bind = "127.0.0.1:8081"
            public_host = "pool2.blazarforce.net"
            pool_name = "BBC Pool 2"
            worker_namespace = "pool2"
            pool_fee_bps = 10
            fee_address = "{b}"
            payout_keystore = "/var/lib/bbc-pool2/payout.keystore"
            payout_password_file = "/var/lib/bbc-pool2/payout.pw"
            "#
        ))
        .unwrap();
        one.validate().unwrap();
        two.validate().unwrap();
        assert_ne!(one.payout_address, two.payout_address);
        assert_ne!(one.payout_contract, two.payout_contract);
        assert_ne!(one.db_path, two.db_path);
        assert_eq!(two.db_path, PathBuf::from("/var/lib/bbc-pool2/pool.sqlite"));
        assert_ne!(one.stratum_bind, two.stratum_bind);
        assert_ne!(one.stats_bind, two.stats_bind);
        assert_ne!(one.public_host, two.public_host);
        assert_eq!(one.pool_fee_bps, 0);
        assert_eq!(two.pool_fee_bps, 10);
        assert_eq!(two.worker_namespace, "pool2");
        assert_eq!(two.fee_recipient(), b);
        assert!(two.has_payout_key());
        assert!(!one.has_payout_key());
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
