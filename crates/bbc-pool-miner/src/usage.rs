//! GPU / CPU usage pacing.
//!
//! At 100% the miner keeps the full dispatch batch and inserts no sleep. Below 100%
//! each dispatch is shortened so the desktop stays responsive, then the worker sleeps
//! the rest of the duty cycle. Sleeps wake immediately on Stop, Pause, a live usage
//! change, or a new Stratum job.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Lowest usage the slider and CLI accept.
pub const MIN_USAGE: u8 = 1;
/// Full speed. No artificial sleep and no batch scaling.
pub const MAX_USAGE: u8 = 100;
/// Default when nothing is saved.
pub const DEFAULT_USAGE: u8 = 100;
/// 10% preset.
pub const PRESET_10: u8 = 10;
/// 25% preset.
pub const PRESET_25: u8 = 25;
/// Light preset for desktop use.
pub const PRESET_LIGHT: u8 = 30;
/// 50% preset.
pub const PRESET_50: u8 = 50;
/// Balanced preset.
pub const PRESET_BALANCED: u8 = 65;
/// 80% preset.
pub const PRESET_80: u8 = 80;
/// Full preset.
pub const PRESET_FULL: u8 = 100;
/// Floor for a throttled GPU dispatch. Short enough to yield, large enough that
/// OpenCL launch overhead does not dominate.
pub const MIN_GPU_BATCH: u64 = 1 << 18;
/// Ignore pacing after a stall or the first DAG build, which can take seconds.
const PACE_WORK_CAP: Duration = Duration::from_secs(2);
/// Upper bound on one idle slice so a usage change is never stuck behind a long sleep.
const PACE_IDLE_CAP: Duration = Duration::from_millis(1_000);

/// Clamp a raw percent into `1..=100`.
pub fn clamp_usage(raw: u32) -> u8 {
    raw.clamp(u32::from(MIN_USAGE), u32::from(MAX_USAGE)) as u8
}

/// Parse a CLI or settings value. Out-of-range numbers are rejected.
pub fn parse_usage(raw: u32) -> Result<u8, String> {
    if raw < u32::from(MIN_USAGE) || raw > u32::from(MAX_USAGE) {
        return Err(format!("usage must be between {MIN_USAGE} and {MAX_USAGE}"));
    }
    Ok(raw as u8)
}

/// GPU nonces to dispatch at `usage`. 100% keeps `full` unchanged.
pub fn scaled_gpu_batch(full: u64, usage: u8) -> u64 {
    let usage = clamp_usage(u32::from(usage));
    if usage >= MAX_USAGE || full == 0 {
        return full;
    }
    let scaled = full.saturating_mul(u64::from(usage)) / 100;
    scaled.max(MIN_GPU_BATCH.min(full)).min(full).max(1)
}

/// CPU nonces per inner loop at `usage`. 100% keeps `full` unchanged.
pub fn scaled_cpu_batch(full: u64, usage: u8) -> u64 {
    let usage = clamp_usage(u32::from(usage));
    if usage >= MAX_USAGE || full == 0 {
        return full.max(1);
    }
    let scaled = full.saturating_mul(u64::from(usage)) / 100;
    scaled.max(1).min(full)
}

/// Idle time after `work` so busy / (busy + idle) ≈ `usage`%.
///
/// 100% returns zero. A DAG build or other stall longer than two seconds is not
/// paced, so the first job does not sit idle afterwards.
pub fn idle_after_work(work: Duration, usage: u8) -> Duration {
    let usage = clamp_usage(u32::from(usage));
    if usage >= MAX_USAGE || work.is_zero() || work > PACE_WORK_CAP {
        return Duration::ZERO;
    }
    let idle_ns = work
        .as_nanos()
        .saturating_mul(u128::from(MAX_USAGE - usage))
        / u128::from(usage);
    let idle = Duration::from_nanos(u64::try_from(idle_ns).unwrap_or(u64::MAX));
    idle.min(PACE_IDLE_CAP)
}

/// Saved CLI / shared miner usage preferences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MinerPrefs {
    /// GPU usage percent.
    pub gpu_usage: u8,
    /// CPU usage percent.
    pub cpu_usage: u8,
}

impl Default for MinerPrefs {
    fn default() -> Self {
        Self {
            gpu_usage: DEFAULT_USAGE,
            cpu_usage: DEFAULT_USAGE,
        }
    }
}

impl MinerPrefs {
    /// Clamp stored values into range.
    pub fn sanitized(mut self) -> Self {
        self.gpu_usage = clamp_usage(u32::from(self.gpu_usage));
        self.cpu_usage = clamp_usage(u32::from(self.cpu_usage));
        self
    }
}

/// Load prefs. Missing or corrupt files return defaults.
pub fn load_prefs(path: &Path) -> MinerPrefs {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<MinerPrefs>(&raw)
            .unwrap_or_default()
            .sanitized(),
        Err(err) if err.kind() == ErrorKind::NotFound => MinerPrefs::default(),
        Err(_) => MinerPrefs::default(),
    }
}

/// Persist prefs.
pub fn save_prefs(path: &Path, prefs: &MinerPrefs) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let raw =
        serde_json::to_string_pretty(&prefs.clone().sanitized()).map_err(|e| e.to_string())?;
    std::fs::write(path, raw).map_err(|e| e.to_string())
}

/// Prefs path inside `data_dir`.
pub fn prefs_path(data_dir: &Path) -> PathBuf {
    data_dir.join("miner-prefs.json")
}

/// Settings directory from an environment lookup. Matches the desktop UI.
///
/// Windows: `%APPDATA%\bbc-pool-miner`, or `%USERPROFILE%\AppData\Roaming\bbc-pool-miner`.
/// Unix: `$XDG_DATA_HOME/bbc-pool-miner` or `$HOME/.bbc-pool-miner`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_usage_bounds_slider_and_cli_values() {
        assert_eq!(clamp_usage(0), MIN_USAGE);
        assert_eq!(clamp_usage(1), 1);
        assert_eq!(clamp_usage(9), 9);
        assert_eq!(clamp_usage(10), 10);
        assert_eq!(clamp_usage(25), PRESET_25);
        assert_eq!(clamp_usage(30), PRESET_LIGHT);
        assert_eq!(clamp_usage(50), PRESET_50);
        assert_eq!(clamp_usage(65), PRESET_BALANCED);
        assert_eq!(clamp_usage(80), PRESET_80);
        assert_eq!(clamp_usage(100), PRESET_FULL);
        assert_eq!(clamp_usage(101), MAX_USAGE);
        assert_eq!(clamp_usage(1_000), MAX_USAGE);
        assert!(parse_usage(0).is_err());
        assert!(parse_usage(101).is_err());
        assert_eq!(parse_usage(1).unwrap(), 1);
        assert_eq!(parse_usage(10).unwrap(), 10);
        assert_eq!(parse_usage(25).unwrap(), 25);
        assert_eq!(parse_usage(50).unwrap(), 50);
        assert_eq!(parse_usage(80).unwrap(), 80);
        assert_eq!(parse_usage(100).unwrap(), 100);
    }

    #[test]
    fn batch_scaling_is_identity_at_full_speed() {
        let gpu = 1 << 22;
        assert_eq!(scaled_gpu_batch(gpu, 100), gpu);
        assert_eq!(scaled_cpu_batch(32, 100), 32);
        assert_eq!(scaled_gpu_batch(gpu, 50), gpu / 2);
        assert_eq!(scaled_gpu_batch(gpu, 10), gpu / 10);
        assert_eq!(scaled_gpu_batch(gpu, 25), gpu / 4);
        assert_eq!(scaled_gpu_batch(gpu, 80), gpu * 80 / 100);
        assert!(scaled_gpu_batch(gpu, 10) >= MIN_GPU_BATCH);
        assert_eq!(scaled_gpu_batch(1 << 16, 10), 1 << 16);
        assert_eq!(scaled_cpu_batch(32, 10), 3);
        assert_eq!(scaled_cpu_batch(1, 10), 1);
        assert_eq!(scaled_cpu_batch(32, 50), 16);
        assert_eq!(scaled_cpu_batch(32, 25), 8);
        assert_eq!(scaled_cpu_batch(100, 1), 1);
    }

    #[test]
    fn duty_cycle_idle_matches_usage_and_is_zero_at_full() {
        let work = Duration::from_millis(100);
        assert_eq!(idle_after_work(work, 100), Duration::ZERO);
        assert_eq!(idle_after_work(Duration::ZERO, 50), Duration::ZERO);
        assert_eq!(idle_after_work(work, 50), Duration::from_millis(100));
        assert_eq!(idle_after_work(work, 25), Duration::from_millis(300));
        assert_eq!(idle_after_work(work, 80), Duration::from_millis(25));
        assert_eq!(idle_after_work(work, 10), Duration::from_millis(900));
        let light = idle_after_work(work, 30);
        assert!(light >= Duration::from_millis(233) && light <= Duration::from_millis(234));
        assert_eq!(
            idle_after_work(Duration::from_secs(5), 30),
            Duration::ZERO,
            "DAG-length work must not insert a multi-second sleep"
        );
        assert_eq!(
            idle_after_work(Duration::from_millis(1_500), 10),
            PACE_IDLE_CAP
        );
    }

    #[test]
    fn prefs_roundtrip_and_clamp_corrupt_values() {
        let dir = std::env::temp_dir().join(format!(
            "bbc-pool-miner-prefs-{}-{}",
            std::process::id(),
            "roundtrip"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = prefs_path(&dir);
        assert_eq!(load_prefs(&path), MinerPrefs::default());
        save_prefs(
            &path,
            &MinerPrefs {
                gpu_usage: 65,
                cpu_usage: 30,
            },
        )
        .unwrap();
        let loaded = load_prefs(&path);
        assert_eq!(loaded.gpu_usage, 65);
        assert_eq!(loaded.cpu_usage, 30);

        std::fs::write(&path, r#"{"gpu_usage":0,"cpu_usage":250}"#).unwrap();
        let clamped = load_prefs(&path);
        assert_eq!(clamped.gpu_usage, MIN_USAGE);
        assert_eq!(clamped.cpu_usage, MAX_USAGE);

        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_prefs(&path), MinerPrefs::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
