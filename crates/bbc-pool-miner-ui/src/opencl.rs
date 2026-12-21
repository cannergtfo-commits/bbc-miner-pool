//! Detect OpenCL GPUs without linking OpenCL at build time.
//!
//! `cl3` loads `libOpenCL.so.1` or `OpenCL.dll` when the process starts the
//! probe. No loader, no platform, or only a CPU device means there is no GPU,
//! and the caller keeps the CPU backend.

use bbc_pool_miner::clean_text;
use std::sync::OnceLock;

/// Longest device name shown in the UI.
const MAX_NAME: usize = 80;
/// Settings only accept device indexes `0..=63`.
const MAX_DEVICES: usize = 64;

/// One OpenCL GPU, in the order the ICD enumerates them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenClDevice {
    /// Index passed to the miner as `--device`.
    pub index: usize,
    /// Vendor device name, with control characters stripped.
    pub name: String,
}

/// GPUs found on this machine. The probe runs once; a failure is an empty list.
pub fn devices() -> &'static [OpenClDevice] {
    static CACHE: OnceLock<Vec<OpenClDevice>> = OnceLock::new();
    CACHE
        .get_or_init(|| std::panic::catch_unwind(probe).unwrap_or_default())
        .as_slice()
}

/// Whether at least one OpenCL GPU is available.
pub fn gpu_present() -> bool {
    !devices().is_empty()
}

fn probe() -> Vec<OpenClDevice> {
    if !cl3::is_opencl_runtime_available() {
        return Vec::new();
    }
    let Ok(platforms) = cl3::platform::get_platform_ids() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for platform in platforms {
        let Ok(ids) = cl3::device::get_device_ids(platform, cl3::device::CL_DEVICE_TYPE_GPU) else {
            continue;
        };
        for id in ids {
            if found.len() >= MAX_DEVICES {
                return found;
            }
            let index = found.len();
            let name = cl3::device::get_device_info(id, cl3::device::CL_DEVICE_NAME)
                .ok()
                .and_then(device_name)
                .unwrap_or_else(|| format!("OpenCL GPU {index}"));
            found.push(OpenClDevice { index, name });
        }
    }
    found
}

fn device_name(info: cl3::info_type::InfoType) -> Option<String> {
    let cl3::info_type::InfoType::VecUchar(bytes) = info else {
        return None;
    };
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let text = String::from_utf8_lossy(&bytes[..end]);
    let cleaned = clean_text(text.trim(), MAX_NAME);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_is_stable_and_indexed() {
        let first = devices();
        let second = devices();
        assert_eq!(first, second);
        for (i, dev) in first.iter().enumerate() {
            assert_eq!(dev.index, i);
            assert!(!dev.name.is_empty());
            assert!(dev.name.len() <= MAX_NAME);
        }
        assert_eq!(gpu_present(), !first.is_empty());
    }
}
