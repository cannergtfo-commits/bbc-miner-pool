//! Pool-miner UI settings.

use bbc_pool_miner::{
    DEFAULT_CPU_POOL, DEFAULT_POOL, DEFAULT_USAGE, MinerConfig, MinerPrefs, clamp_usage,
    engine::MAX_WORKER_LEN, parse_usage, prefs_path, sanitize_worker, save_prefs,
    validate_payout_address,
};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Pool picker value for Pool #1 (0% fee).
pub const POOL1: &str = "pool1";
/// Pool picker value for Pool #2 (0.1% fee).
pub const POOL2: &str = "pool2";
/// Pool picker value for any other pool address.
pub const CUSTOM: &str = "custom";
/// Pool #2 GPU / high-hashrate Stratum endpoint.
pub const POOL2_GPU: &str = "pool2.blazarforce.net:3335";
/// Pool #2 CPU / AI-agent Stratum endpoint.
pub const POOL2_CPU: &str = "pool2.blazarforce.net:3336";

/// Maximum CPU threads.
pub const MAX_THREADS: usize = 256;

/// Persisted UI settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Pool host:port.
    pub pool: String,
    /// Pool picker choice: `pool1`, `pool2` or `custom`. Empty in files saved
    /// before the picker existed; then it is inferred from `pool`.
    #[serde(default)]
    pub pool_choice: String,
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
    /// GPU usage percent (1-100).
    pub gpu_usage: u8,
    /// CPU usage percent (1-100).
    pub cpu_usage: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pool: DEFAULT_POOL.into(),
            pool_choice: POOL1.into(),
            tls: false,
            tls_ca: None,
            address: String::new(),
            worker: default_worker_name(),
            backend: "cpu".into(),
            threads: 1,
            device: 0,
            gpu_usage: DEFAULT_USAGE,
            cpu_usage: DEFAULT_USAGE,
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
            gpu_usage: clamp_usage(u32::from(self.gpu_usage)),
            cpu_usage: clamp_usage(u32::from(self.cpu_usage)),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Address validity for the UI.
    pub fn address_ok(&self) -> bool {
        validate_payout_address(&self.address).is_ok()
    }
}

/// True when the backend mines on a GPU (OpenCL or CUDA), which uses the
/// high-hashrate Stratum port. CPU uses the low-difficulty port.
pub fn backend_is_gpu(backend: &str) -> bool {
    backend != "cpu"
}

/// Stratum endpoint of a known pool for the given backend.
pub fn known_pool_endpoint(choice: &str, backend: &str) -> Option<&'static str> {
    match (choice, backend_is_gpu(backend)) {
        (POOL1, true) => Some(DEFAULT_POOL),
        (POOL1, false) => Some(DEFAULT_CPU_POOL),
        (POOL2, true) => Some(POOL2_GPU),
        (POOL2, false) => Some(POOL2_CPU),
        _ => None,
    }
}

fn normalize_pool(pool: &str) -> String {
    let p = pool.trim().to_ascii_lowercase();
    let p = p
        .strip_prefix("stratum+tcp://")
        .or_else(|| p.strip_prefix("stratum+ssl://"))
        .unwrap_or(&p);
    p.trim_end_matches('/').to_string()
}

/// Which picker entry a saved pool address belongs to.
pub fn choice_for_pool(pool: &str) -> &'static str {
    let p = normalize_pool(pool);
    if p == DEFAULT_POOL || p == DEFAULT_CPU_POOL {
        POOL1
    } else if p == POOL2_GPU || p == POOL2_CPU {
        POOL2
    } else {
        CUSTOM
    }
}

impl Settings {
    /// Fill in or correct `pool_choice`.
    ///
    /// Files saved before the picker existed have no `pool_choice`; they map to
    /// Pool #1, Pool #2 or Custom from the saved pool address. A saved choice is
    /// kept when it still matches the saved address.
    fn reconcile_pool_choice(&mut self) {
        let inferred = choice_for_pool(&self.pool);
        match self.pool_choice.as_str() {
            POOL1 | POOL2 if self.pool_choice == inferred => {}
            CUSTOM => {}
            _ => self.pool_choice = inferred.to_string(),
        }
    }
}

/// Load settings.
///
/// A missing `settings.json` is a first launch: the pool is
/// [`DEFAULT_POOL`] for OpenCL and [`DEFAULT_CPU_POOL`] for CPU, the worker
/// name is this machine's hostname (or `rig1`), and the backend is `opencl`
/// on device 0 when an OpenCL GPU is present. An existing file is used as
/// saved. A file that cannot be parsed falls back to [`Settings::default`],
/// which stays on CPU.
pub fn load(path: &Path) -> Settings {
    load_with_opencl(path, !bbc_pool_miner::gpu_inventory().opencl.is_empty())
}

/// [`load`], with OpenCL detection supplied by the caller so startup probes once.
pub fn load_with_opencl(path: &Path, opencl_gpu: bool) -> Settings {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<Settings>(&raw)
            .unwrap_or_else(|_| Settings::default())
            .sanitized(),
        Err(err) if err.kind() == ErrorKind::NotFound => fresh_settings(opencl_gpu),
        Err(_) => Settings::default(),
    }
}

impl Settings {
    fn sanitized(mut self) -> Self {
        self.gpu_usage = clamp_usage(u32::from(self.gpu_usage));
        self.cpu_usage = clamp_usage(u32::from(self.cpu_usage));
        self.reconcile_pool_choice();
        self
    }
}

/// First-launch settings. `opencl_gpu` selects the OpenCL backend on device 0.
fn fresh_settings(opencl_gpu: bool) -> Settings {
    Settings {
        pool: if opencl_gpu {
            DEFAULT_POOL.into()
        } else {
            DEFAULT_CPU_POOL.into()
        },
        pool_choice: POOL1.into(),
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
    std::fs::write(path, raw).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        let _ = save_prefs(
            &prefs_path(dir),
            &MinerPrefs {
                gpu_usage: clamp_usage(u32::from(settings.gpu_usage)),
                cpu_usage: clamp_usage(u32::from(settings.cpu_usage)),
            },
        );
    }
    Ok(())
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
    let choice = match patch.pool_choice.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(c @ (POOL1 | POOL2 | CUSTOM)) => Some(c.to_string()),
        Some(_) => return Err("pool choice must be pool1, pool2 or custom".into()),
    };
    if let Some(pool) = &patch.pool {
        bbc_pool_miner::engine::validate_pool_addr(pool)?;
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
    // Pool picker. A known pool sets the host and the port for the backend;
    // Custom keeps whatever pool address is saved or sent.
    let backend_changed = patch.backend.is_some();
    match choice.as_deref() {
        Some(c @ (POOL1 | POOL2)) => {
            cur.pool_choice = c.to_string();
            if let Some(endpoint) = known_pool_endpoint(c, &cur.backend) {
                cur.pool = endpoint.to_string();
            }
        }
        Some(_) => {
            cur.pool_choice = CUSTOM.to_string();
            if let Some(pool) = &patch.pool {
                cur.pool = pool.trim().to_string();
            }
        }
        None => {
            if let Some(pool) = &patch.pool {
                cur.pool = pool.trim().to_string();
                cur.pool_choice = choice_for_pool(&cur.pool).to_string();
            } else if backend_changed && matches!(cur.pool_choice.as_str(), POOL1 | POOL2) {
                // Switching GPU <-> CPU moves a known pool to its matching port.
                if let Some(endpoint) = known_pool_endpoint(&cur.pool_choice, &cur.backend) {
                    cur.pool = endpoint.to_string();
                }
            }
        }
    }
    if let Some(device) = patch.device {
        if device > 63 {
            return Err("device index is too large".into());
        }
        cur.device = device;
    }
    if let Some(gpu_usage) = patch.gpu_usage {
        cur.gpu_usage = parse_usage(u32::from(gpu_usage))?;
    }
    if let Some(cpu_usage) = patch.cpu_usage {
        cur.cpu_usage = parse_usage(u32::from(cpu_usage))?;
    }
    Ok(())
}

/// True when a patch only touches live usage fields.
pub fn patch_is_live_usage(patch: &SettingsPatch) -> bool {
    let usage = patch.gpu_usage.is_some() || patch.cpu_usage.is_some();
    usage
        && patch.pool.is_none()
        && patch.pool_choice.is_none()
        && patch.tls.is_none()
        && patch.address.is_none()
        && patch.worker.is_none()
        && patch.backend.is_none()
        && patch.threads.is_none()
        && patch.device.is_none()
}

/// Partial settings body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SettingsPatch {
    /// Pool host:port.
    pub pool: Option<String>,
    /// Pool picker choice: `pool1`, `pool2` or `custom`.
    pub pool_choice: Option<String>,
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
    /// GPU usage percent.
    pub gpu_usage: Option<u8>,
    /// CPU usage percent.
    pub cpu_usage: Option<u8>,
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
        assert_eq!(settings.gpu_usage, 100);
        assert_eq!(settings.cpu_usage, 100);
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
        assert_eq!(cpu.pool, DEFAULT_CPU_POOL);
        assert_eq!(cpu.pool, "pool.blazarforce.net:3334");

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
        let expected = fresh_settings(!bbc_pool_miner::gpu_inventory().opencl.is_empty());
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
    fn usage_settings_persist_and_reject_out_of_range() {
        let dir = scratch("usage");
        let path = dir.join("settings.json");
        let mut saved = Settings {
            gpu_usage: 65,
            cpu_usage: 30,
            ..Settings::default()
        };
        save(&path, &saved).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.gpu_usage, 65);
        assert_eq!(loaded.cpu_usage, 30);
        let prefs = bbc_pool_miner::load_prefs(&bbc_pool_miner::prefs_path(&dir));
        assert_eq!(prefs.gpu_usage, 65);
        assert_eq!(prefs.cpu_usage, 30);

        let mut patch = SettingsPatch {
            gpu_usage: Some(0),
            ..SettingsPatch::default()
        };
        assert!(apply_patch(&mut saved, &patch).is_err());
        patch.gpu_usage = Some(25);
        apply_patch(&mut saved, &patch).unwrap();
        assert_eq!(saved.gpu_usage, 25);
        assert!(patch_is_live_usage(&patch));
        patch.threads = Some(2);
        assert!(!patch_is_live_usage(&patch));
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

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bbc-pool-pick-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn old_settings_without_pool_choice_map_to_the_right_pool() {
        let d = tmp("old");
        for (pool, want) in [
            ("pool.blazarforce.net:3333", POOL1),
            ("pool.blazarforce.net:3334", POOL1),
            ("pool2.blazarforce.net:3335", POOL2),
            ("pool2.blazarforce.net:3336", POOL2),
            ("POOL2.blazarforce.net:3335", POOL2),
            ("127.0.0.1:3333", CUSTOM),
            ("mine.example.org:4444", CUSTOM),
        ] {
            let path = d.join("settings.json");
            std::fs::write(
                &path,
                format!(r#"{{"pool":"{pool}","backend":"opencl","address":""}}"#),
            )
            .unwrap();
            let s = load_with_opencl(&path, true);
            assert_eq!(s.pool, pool, "{pool}");
            assert_eq!(s.pool_choice, want, "{pool}");
        }
    }

    #[test]
    fn picker_sets_host_and_backend_port_and_persists() {
        let mut s = fresh_settings(true);
        assert_eq!(s.pool_choice, POOL1);
        apply_patch(
            &mut s,
            &SettingsPatch {
                pool_choice: Some(POOL2.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool, POOL2_GPU);
        // GPU -> CPU moves Pool #2 to its CPU port.
        apply_patch(
            &mut s,
            &SettingsPatch {
                backend: Some("cpu".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool, POOL2_CPU);
        assert_eq!(s.pool_choice, POOL2);
        // CPU -> GPU back to the GPU port.
        apply_patch(
            &mut s,
            &SettingsPatch {
                backend: Some("opencl".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool, POOL2_GPU);
        apply_patch(
            &mut s,
            &SettingsPatch {
                pool_choice: Some(POOL1.into()),
                backend: Some("cpu".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool, DEFAULT_CPU_POOL);
        // Custom keeps the typed address across backend changes.
        apply_patch(
            &mut s,
            &SettingsPatch {
                pool_choice: Some(CUSTOM.into()),
                pool: Some("mine.example.org:4444".into()),
                ..Default::default()
            },
        )
        .unwrap();
        apply_patch(
            &mut s,
            &SettingsPatch {
                backend: Some("opencl".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool, "mine.example.org:4444");
        assert_eq!(s.pool_choice, CUSTOM);
        assert!(
            apply_patch(
                &mut s,
                &SettingsPatch {
                    pool_choice: Some("pool3".into()),
                    ..Default::default()
                },
            )
            .is_err()
        );

        let d = tmp("persist");
        let path = d.join("settings.json");
        s.pool_choice = POOL2.into();
        s.pool = POOL2_GPU.into();
        save(&path, &s).unwrap();
        let back = load_with_opencl(&path, true);
        assert_eq!(back.pool_choice, POOL2);
        assert_eq!(back.pool, POOL2_GPU);
    }

    #[test]
    fn typing_a_pool_address_updates_the_choice() {
        let mut s = fresh_settings(false);
        apply_patch(
            &mut s,
            &SettingsPatch {
                pool: Some(POOL2_CPU.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool_choice, POOL2);
        apply_patch(
            &mut s,
            &SettingsPatch {
                pool: Some("other.example:3333".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.pool_choice, CUSTOM);
    }
}
