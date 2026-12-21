//! Pool-miner UI settings.

use bbc_pool_miner::{
    DEFAULT_POOL, MinerConfig, engine::MAX_WORKER_LEN, sanitize_worker, validate_payout_address,
};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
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
            worker: default_worker_name(),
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

/// Load settings.
///
/// A missing `settings.json` is a first launch: the pool is
/// [`DEFAULT_POOL`], the worker name is this machine's hostname (or `rig1`),
/// and the backend is `opencl` on device 0 when an OpenCL GPU is present.
/// An existing file is used as saved. A file that cannot be parsed falls back
/// to [`Settings::default`], which stays on CPU.
pub fn load(path: &Path) -> Settings {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|_| Settings::default()),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            fresh_settings(crate::opencl::gpu_present())
        }
        Err(_) => Settings::default(),
    }
}

/// First-launch settings. `opencl_gpu` selects the OpenCL backend on device 0.
fn fresh_settings(opencl_gpu: bool) -> Settings {
    Settings {
        backend: if opencl_gpu {
            "opencl".into()
        } else {
            "cpu".into()
        },
        device: 0,
        ..Settings::default()
    }
}

/// Worker name for a fresh install: hostname, or `rig1` when that is unusable.
pub fn default_worker_name() -> String {
    worker_from_hostname(&hostname_raw())
}

fn hostname_raw() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(value) = std::fs::read_to_string(path) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

fn worker_from_hostname(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if out.len() >= MAX_WORKER_LEN {
            break;
        }
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
        }
    }
    if sanitize_worker(&out).is_ok() {
        out
    } else {
        "rig1".to_string()
    }
}

/// Persist settings.
pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let raw = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(path, raw).map_err(|e| e.to_string())
}

/// Default data directory (`~/.bbc-pool-miner`).
///
/// Unix uses `HOME`. Windows uses `USERPROFILE` when `HOME` is unset, which
/// is the usual case for a double-clicked `.bat` file.
pub fn default_data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".bbc-pool-miner"))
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

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bbc-pool-miner-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_point_at_the_public_pool() {
        let settings = Settings::default();
        assert_eq!(settings.pool, DEFAULT_POOL);
        assert_eq!(settings.pool, "pool.blazarforce.net:3333");
        assert_eq!(settings.backend, "cpu");
        assert_eq!(settings.device, 0);
        assert_eq!(settings.worker, default_worker_name());
        assert!(sanitize_worker(&settings.worker).is_ok());
    }

    #[test]
    fn worker_name_uses_hostname_or_rig1() {
        assert_eq!(worker_from_hostname("My Rig!"), "MyRig");
        assert_eq!(worker_from_hostname("rig-01"), "rig-01");
        assert_eq!(worker_from_hostname("   "), "rig1");
        assert_eq!(worker_from_hostname("@@@"), "rig1");
        assert_eq!(worker_from_hostname(&"a".repeat(40)), "a".repeat(32));
        assert_eq!(worker_from_hostname("münchen"), "mnchen");
    }

    #[test]
    fn first_launch_selects_opencl_only_when_a_gpu_exists() {
        let cpu = fresh_settings(false);
        assert_eq!(cpu.backend, "cpu");
        assert_eq!(cpu.device, 0);
        assert_eq!(cpu.pool, DEFAULT_POOL);

        let gpu = fresh_settings(true);
        assert_eq!(gpu.backend, "opencl");
        assert_eq!(gpu.device, 0);
        assert_eq!(gpu.pool, DEFAULT_POOL);
        assert_eq!(gpu.worker, default_worker_name());
    }

    #[test]
    fn missing_file_is_first_launch_and_does_not_write() {
        let dir = scratch("missing");
        let path = dir.join("settings.json");
        let loaded = load(&path);
        let expected = fresh_settings(crate::opencl::gpu_present());
        assert_eq!(loaded.pool, expected.pool);
        assert_eq!(loaded.backend, expected.backend);
        assert_eq!(loaded.device, expected.device);
        assert_eq!(loaded.worker, expected.worker);
        assert!(!path.exists());
    }

    #[test]
    fn existing_file_is_not_replaced_by_detection() {
        let dir = scratch("saved");
        let path = dir.join("settings.json");
        let mut saved = Settings {
            pool: "127.0.0.1:3333".into(),
            backend: "cpu".into(),
            worker: "keepme".into(),
            device: 3,
            ..Settings::default()
        };
        save(&path, &saved).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.pool, "127.0.0.1:3333");
        assert_eq!(loaded.backend, "cpu");
        assert_eq!(loaded.worker, "keepme");
        assert_eq!(loaded.device, 3);

        saved.backend = "opencl".into();
        saved.device = 0;
        save(&path, &saved).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.backend, "opencl");
        assert_eq!(loaded.device, 0);
    }

    #[test]
    fn corrupt_file_stays_on_cpu() {
        let dir = scratch("corrupt");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{not json").unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.backend, "cpu");
        assert_eq!(loaded.pool, DEFAULT_POOL);
    }

    #[test]
    fn data_dir_uses_home_or_userprofile() {
        if std::env::var_os("HOME").is_none() && std::env::var_os("USERPROFILE").is_none() {
            assert!(default_data_dir().is_none());
            return;
        }
        let dir = default_data_dir().unwrap();
        assert_eq!(
            dir.file_name().and_then(|s| s.to_str()),
            Some(".bbc-pool-miner")
        );
    }
}
