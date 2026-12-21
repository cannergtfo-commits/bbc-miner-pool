//! Pool-miner UI settings.

use bbc_pool_miner::{DEFAULT_POOL, MinerConfig, sanitize_worker, validate_payout_address};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Maximum CPU threads.
pub const MAX_THREADS: usize = 256;

/// Persisted UI settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Pool host:port.
    pub pool: String,
    /// TLS toggle.
    pub tls: bool,
    /// Optional CA PEM path.
    pub tls_ca: Option<PathBuf>,
    /// Payout address.
    pub address: String,
    /// Worker name.
    pub worker: String,
    /// cpu | cuda | opencl.
    pub backend: String,
    /// CPU threads.
    pub threads: usize,
    /// GPU device index.
    pub device: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pool: DEFAULT_POOL.into(),
            tls: false,
            tls_ca: None,
            address: String::new(),
            worker: "cpu0".into(),
            backend: "cpu".into(),
            threads: 1,
            device: 0,
        }
    }
}

impl Settings {
    /// Convert to a miner config after validation.
    pub fn miner_config(&self) -> Result<MinerConfig, String> {
        let cfg = MinerConfig {
            pool: self.pool.clone(),
            address: self.address.clone(),
            worker: self.worker.clone(),
            backend: self.backend.clone(),
            threads: self.threads.max(1),
            device: self.device,
            tls: self.tls,
            tls_ca: self.tls_ca.clone(),
            batch: 32,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Address validity for the UI.
    pub fn address_ok(&self) -> bool {
        validate_payout_address(&self.address).is_ok()
    }
}

/// Load settings or defaults.
pub fn load(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Persist settings.
pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let raw = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(path, raw).map_err(|e| e.to_string())
}

/// Settings directory from an environment lookup.
///
/// On Windows (`windows == true`): `%APPDATA%\bbc-pool-miner`, or
/// `%USERPROFILE%\AppData\Roaming\bbc-pool-miner` when `APPDATA` is unset.
/// On Unix and macOS: `$XDG_DATA_HOME/bbc-pool-miner` when `XDG_DATA_HOME` is set,
/// otherwise the historical `$HOME/.bbc-pool-miner`.
pub fn data_dir_from_env(env: &dyn Fn(&str) -> Option<OsString>, windows: bool) -> Option<PathBuf> {
    let get = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if windows {
        get("APPDATA")
            .or_else(|| get("USERPROFILE").map(|p| p.join("AppData").join("Roaming")))
            .map(|p| p.join("bbc-pool-miner"))
    } else if let Some(xdg) = get("XDG_DATA_HOME") {
        Some(xdg.join("bbc-pool-miner"))
    } else {
        get("HOME").map(|p| p.join(".bbc-pool-miner"))
    }
}

/// Default data directory for this operating system.
pub fn default_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        data_dir_from_env(&|k| std::env::var_os(k), true)
    }
    #[cfg(not(windows))]
    {
        data_dir_from_env(&|k| std::env::var_os(k), false)
    }
}

/// Apply a partial settings update.
pub fn apply_patch(cur: &mut Settings, patch: &SettingsPatch) -> Result<(), String> {
    if let Some(pool) = &patch.pool {
        bbc_pool_miner::engine::validate_pool_addr(pool)?;
        cur.pool = pool.trim().to_string();
    }
    if let Some(tls) = patch.tls {
        cur.tls = tls;
    }
    if let Some(address) = &patch.address {
        if address.trim().is_empty() {
            cur.address.clear();
        } else {
            cur.address = validate_payout_address(address)?;
        }
    }
    if let Some(worker) = &patch.worker {
        cur.worker = sanitize_worker(worker)?;
    }
    if let Some(backend) = &patch.backend {
        match backend.as_str() {
            "cpu" | "cuda" | "opencl" => cur.backend = backend.clone(),
            _ => return Err("unknown backend".into()),
        }
    }
    if let Some(threads) = patch.threads {
        if threads == 0 || threads > MAX_THREADS {
            return Err(format!("threads must be between 1 and {MAX_THREADS}"));
        }
        cur.threads = threads;
    }
    if let Some(device) = patch.device {
        if device > 63 {
            return Err("device index is too large".into());
        }
        cur.device = device;
    }
    Ok(())
}

/// Partial settings body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SettingsPatch {
    /// Pool host:port.
    pub pool: Option<String>,
    /// TLS toggle.
    pub tls: Option<bool>,
    /// Payout address.
    pub address: Option<String>,
    /// Worker name.
    pub worker: Option<String>,
    /// Backend.
    pub backend: Option<String>,
    /// Threads.
    pub threads: Option<usize>,
    /// Device.
    pub device: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(map: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |k| {
            map.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| OsString::from(*v))
        }
    }

    #[test]
    fn windows_settings_dir_uses_appdata_then_userprofile() {
        let appdata = data_dir_from_env(
            &env(&[
                ("APPDATA", r"D:\AppData\Roaming"),
                ("USERPROFILE", r"C:\Users\miner"),
            ]),
            true,
        )
        .unwrap();
        assert_eq!(
            appdata,
            PathBuf::from(r"D:\AppData\Roaming").join("bbc-pool-miner")
        );

        let fallback =
            data_dir_from_env(&env(&[("USERPROFILE", r"C:\Users\miner")]), true).unwrap();
        assert_eq!(
            fallback,
            PathBuf::from(r"C:\Users\miner")
                .join("AppData")
                .join("Roaming")
                .join("bbc-pool-miner")
        );

        let empty = data_dir_from_env(
            &env(&[("APPDATA", ""), ("USERPROFILE", r"C:\Users\miner")]),
            true,
        )
        .unwrap();
        assert_eq!(empty, fallback);
        assert!(data_dir_from_env(&env(&[]), true).is_none());
    }

    #[test]
    fn unix_settings_dir_keeps_home_and_honors_xdg() {
        let home = data_dir_from_env(&env(&[("HOME", "/home/miner")]), false).unwrap();
        assert_eq!(home, PathBuf::from("/home/miner/.bbc-pool-miner"));
        let xdg = data_dir_from_env(
            &env(&[
                ("XDG_DATA_HOME", "/home/miner/.local/share"),
                ("HOME", "/home/miner"),
            ]),
            false,
        )
        .unwrap();
        assert_eq!(
            xdg,
            PathBuf::from("/home/miner/.local/share/bbc-pool-miner")
        );
        assert!(data_dir_from_env(&env(&[]), false).is_none());
    }
}
