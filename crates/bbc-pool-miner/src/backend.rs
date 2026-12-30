//! Mining backends.
//!
//! The CPU path evaluates ProgPoW 0.9.4 with the light cache. The OpenCL path (feature
//! `opencl`, on by default) uses the same per-period kernel as `bbc-miner` in
//! blazar-bot-chain: the host scans a nonce range, the device keeps hashes whose top 64
//! bits meet the target, and every reported nonce is re-checked with `bbc-pow` before it
//! can become a share. OpenCL is loaded at runtime, so the binary builds without a vendor
//! SDK. CUDA is the same host interface behind the optional `cuda` feature.

use bbc_crypto::Hash32;
use bbc_miner_gpu::host::{self, GpuError, GpuMiner};
use bbc_miner_gpu::kernel::Backend;
use bbc_pow::{PowAlgorithm, ProgPow094};
use bbc_types::U256;
use bbc_types::params::ChainParams;
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// One candidate nonce that meets the share (or network) target.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    /// Nonce.
    pub nonce: u64,
    /// Mix digest.
    pub mix: Hash32,
    /// Final hash integer.
    pub value: U256,
}

/// Search a nonce range against a share/network target.
pub trait MineBackend: Send {
    /// Evaluate nonces in `[start, start+count)` and return those meeting `target`.
    fn search(
        &mut self,
        preimage: &Hash32,
        height: u64,
        start: u64,
        count: u64,
        target: U256,
        stop: &AtomicBool,
    ) -> Result<Vec<Candidate>, String>;

    /// Backend label (`cpu`, `cuda`, `opencl`).
    fn name(&self) -> &'static str {
        "unknown"
    }

    /// Take GPU candidates dropped or nonces skipped since the previous call.
    fn take_overflow(&mut self) -> bbc_miner_gpu::layout::SearchOverflow {
        bbc_miner_gpu::layout::SearchOverflow::default()
    }

    /// Human-readable device name (GPU model, or the backend label).
    fn device_label(&self) -> String {
        self.name().to_string()
    }

    /// Whether [`Self::search`] already ran the full CPU ProgPoW check.
    ///
    /// GPU backends return device-prefiltered nonces. Those hits still need a 256-bit
    /// CPU verification, which the pool miner runs on a dedicated thread so the GPU
    /// can start the next OpenCL launch immediately.
    fn search_is_verified(&self) -> bool {
        true
    }
}

/// `nonce` lies in `[start, start+count)`, including the final `u64` partition.
pub fn nonce_in_range(start: u64, count: u64, nonce: u64) -> bool {
    nonce >= start && nonce.saturating_sub(start) < count
}

/// Keep a GPU hit only when it is inside the assigned range and meets the full target.
///
/// The device prefilter is the top 64 bits of `target`. The CPU verifier's full 256-bit
/// comparison is what decides a share.
pub fn accept_share(start: u64, count: u64, nonce: u64, value: U256, target: U256) -> bool {
    nonce_in_range(start, count, nonce) && value <= target
}

/// CPU ProgPoW 0.9.4 backend (light cache only). The cache is shared across threads.
#[derive(Clone)]
pub struct CpuBackend {
    algo: Arc<ProgPow094>,
}

impl CpuBackend {
    /// Mainnet ProgPoW verifier.
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            algo: Arc::new(mainnet_algo()?),
        })
    }
}

impl MineBackend for CpuBackend {
    fn search(
        &mut self,
        preimage: &Hash32,
        height: u64,
        start: u64,
        count: u64,
        target: U256,
        stop: &AtomicBool,
    ) -> Result<Vec<Candidate>, String> {
        let mut out = Vec::new();
        let mut nonce = start;
        for _ in 0..count {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let r = self
                .algo
                .evaluate(preimage, height, nonce)
                .map_err(|e| e.to_string())?;
            if accept_share(start, count, nonce, r.value, target) {
                out.push(Candidate {
                    nonce,
                    mix: r.mix_hash,
                    value: r.value,
                });
            }
            nonce = nonce.wrapping_add(1);
        }
        Ok(out)
    }

    fn name(&self) -> &'static str {
        "cpu"
    }
}

/// Nonces between Stop checks inside one GPU `search`.
///
/// 4,194,304 nonces is `bbc-miner-gpu`'s `LAUNCH_MAX` and covers several adaptive ~100 ms
/// OpenCL launches on an 18 MH/s GPU. Passing a shorter range cuts every launch, and cut
/// launches never update the adaptive sizer. The device library cannot see the stop flag
/// or a new share target, so returning here lets the worker drop a stale batch. At solo
/// speed one 4M range finishes in about 230 ms.
pub const GPU_STOP_CHUNK: u64 = 1 << 22;

/// Bound on raw GPU hits waiting for the CPU verifier. A full queue applies backpressure
/// instead of stalling the device on light-cache ProgPoW.
pub const GPU_VERIFY_QUEUE: usize = 256;

/// OpenCL or CUDA device. [`MineBackend::search`] returns the kernel's top-64-bit hits;
/// the engine re-checks each nonce on a dedicated CPU thread with the same ProgPoW
/// implementation the pool uses, so a kernel bug cannot submit an invalid share.
struct LinkedGpu {
    kind: &'static str,
    miner: Box<dyn GpuMiner>,
    cfg: bbc_pow::progpow::ProgPowConfig,
    overflow: bbc_miner_gpu::layout::SearchOverflow,
}

impl LinkedGpu {
    fn open(kind: &'static str, backend: Backend, index: usize) -> Result<Self, String> {
        let _ = host::harden_dll_search();
        let miner = host::open(backend, index).map_err(gpu_msg)?;
        let algo = mainnet_algo()?;
        Ok(Self {
            kind,
            miner,
            cfg: *algo.config(),
            overflow: bbc_miner_gpu::layout::SearchOverflow::default(),
        })
    }
}

impl MineBackend for LinkedGpu {
    fn search(
        &mut self,
        preimage: &Hash32,
        height: u64,
        start: u64,
        count: u64,
        target: U256,
        stop: &AtomicBool,
    ) -> Result<Vec<Candidate>, String> {
        if count == 0 || stop.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        self.miner.prepare(&self.cfg, height).map_err(gpu_msg)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let hi = host::target_hi64(&target.to_be_bytes::<32>());
        let mut out = Vec::new();
        let mut cursor = start;
        let mut left = count;
        while left > 0 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let n = left.min(GPU_STOP_CHUNK);
            let hits = self.miner.search(&preimage.0, cursor, n, hi);
            self.overflow.add(self.miner.take_overflow());
            let hits = hits.map_err(gpu_msg)?;
            cursor = cursor.wrapping_add(n);
            left = left.saturating_sub(n);
            for nonce in hits {
                if nonce_in_range(start, count, nonce) {
                    out.push(Candidate {
                        nonce,
                        mix: Hash32([0; 32]),
                        value: U256::ZERO,
                    });
                }
            }
        }
        Ok(out)
    }

    fn take_overflow(&mut self) -> bbc_miner_gpu::layout::SearchOverflow {
        std::mem::take(&mut self.overflow)
    }

    fn name(&self) -> &'static str {
        self.kind
    }

    fn device_label(&self) -> String {
        self.miner.name()
    }

    fn search_is_verified(&self) -> bool {
        false
    }
}

/// Re-check one GPU nonce with light-cache ProgPoW and the full 256-bit target.
pub fn verify_gpu_nonce(
    algo: &ProgPow094,
    preimage: &Hash32,
    height: u64,
    start: u64,
    count: u64,
    nonce: u64,
    target: U256,
) -> Result<Option<Candidate>, String> {
    let r = algo
        .evaluate(preimage, height, nonce)
        .map_err(|e| e.to_string())?;
    if accept_share(start, count, nonce, r.value, target) {
        Ok(Some(Candidate {
            nonce,
            mix: r.mix_hash,
            value: r.value,
        }))
    } else {
        Ok(None)
    }
}

/// One raw GPU hit waiting for CPU verification.
#[derive(Clone, Debug)]
pub struct RawGpuHit {
    /// Header preimage hashed by the kernel.
    pub preimage: Hash32,
    /// Block height (selects the ProgPoW epoch/period).
    pub height: u64,
    /// Start of the searched nonce range.
    pub start: u64,
    /// Length of the searched nonce range.
    pub count: u64,
    /// Full 256-bit target used for this search.
    pub target: U256,
    /// Device-reported nonce.
    pub nonce: u64,
}

/// GPU stop-check stride, exposed for tests.
pub fn gpu_stop_chunk() -> u64 {
    GPU_STOP_CHUNK
}

/// Mainnet ProgPoW verifier used by the CPU backend and the GPU share checker.
pub fn mainnet_verifier() -> Result<ProgPow094, String> {
    mainnet_algo()
}

/// GPUs the UI can offer. `*_linked` is whether this binary was built with the backend.
/// A linked backend can still have an empty device list when no driver is installed.
#[derive(Clone, Debug, Serialize)]
pub struct GpuInventory {
    /// OpenCL host code is compiled in.
    pub opencl_linked: bool,
    /// CUDA host code is compiled in.
    pub cuda_linked: bool,
    /// OpenCL device names, index 0 first (for example `NVIDIA GeForce RTX 2070 Super …`).
    pub opencl: Vec<String>,
    /// Why the OpenCL list is empty.
    pub opencl_error: Option<String>,
    /// CUDA device names.
    pub cuda: Vec<String>,
    /// Why the CUDA list is empty.
    pub cuda_error: Option<String>,
}

/// Enumerate GPU devices. Safe to call when no driver is installed: the error is returned
/// in the inventory instead of panicking.
pub fn gpu_inventory() -> GpuInventory {
    let _ = host::harden_dll_search();
    let (opencl, opencl_error) = query_devices(Backend::OpenCl, cfg!(feature = "opencl"));
    let (cuda, cuda_error) = query_devices(Backend::Cuda, cfg!(feature = "cuda"));
    GpuInventory {
        opencl_linked: cfg!(feature = "opencl"),
        cuda_linked: cfg!(feature = "cuda"),
        opencl,
        opencl_error,
        cuda,
        cuda_error,
    }
}

fn query_devices(backend: Backend, linked: bool) -> (Vec<String>, Option<String>) {
    let label = match backend {
        Backend::OpenCl => "OpenCL",
        Backend::Cuda => "CUDA",
        Backend::HostC => "host",
    };
    if !linked {
        return (
            Vec::new(),
            Some(gpu_msg(GpuError::NotCompiled(match backend {
                Backend::Cuda => "cuda",
                Backend::OpenCl => "opencl",
                Backend::HostC => "host",
            }))),
        );
    }
    match host::devices(backend) {
        Ok(v) if v.is_empty() => (
            v,
            Some(format!(
                "no {label} GPU found. Install a graphics driver with {label} support. CPU mining still works."
            )),
        ),
        Ok(v) => (v, None),
        Err(e) => (Vec::new(), Some(gpu_msg(e))),
    }
}

/// Build a backend by name. `device` is the OpenCL/CUDA index from [`gpu_inventory`].
pub fn backend_from_name(name: &str, device: usize) -> Result<Box<dyn MineBackend>, String> {
    match name {
        "cpu" => Ok(Box::new(CpuBackend::new()?)),
        "cuda" => Ok(Box::new(LinkedGpu::open("cuda", Backend::Cuda, device)?)),
        "opencl" => Ok(Box::new(LinkedGpu::open(
            "opencl",
            Backend::OpenCl,
            device,
        )?)),
        other => Err(format!("unknown backend {other}")),
    }
}

fn mainnet_algo() -> Result<ProgPow094, String> {
    ProgPow094::for_params(&ChainParams::mainnet()).map_err(|e| e.to_string())
}

fn gpu_msg(err: GpuError) -> String {
    match err {
        GpuError::NotCompiled(backend) => format!(
            "GPU backend `{backend}` is not linked in this build. Rebuild with \
             `cargo build --release -p bbc-pool-miner-ui --features {backend}`"
        ),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_miner_gpu::emulate::{emulate_hash, parse_loop};
    use bbc_miner_gpu::kernel::{self, KernelConfig};
    use bbc_pow::progpow;

    #[test]
    fn nonce_range_includes_final_partition() {
        assert!(nonce_in_range(100, 10, 100));
        assert!(nonce_in_range(100, 10, 109));
        assert!(!nonce_in_range(100, 10, 110));
        assert!(!nonce_in_range(100, 10, 99));
        let start = u64::MAX - 9;
        assert!(nonce_in_range(start, 10, u64::MAX));
        assert!(nonce_in_range(start, 10, start));
        assert!(!nonce_in_range(start, 10, start - 1));
        assert!(!accept_share(
            100,
            10,
            100,
            U256::from(2u8),
            U256::from(1u8)
        ));
        assert!(accept_share(100, 10, 100, U256::from(1u8), U256::from(1u8)));
        assert!(!accept_share(100, 10, 110, U256::from(1u8), U256::MAX));
    }

    #[test]
    fn share_target_prefilter_tracks_difficulty() {
        let easy = bbc_pool_protocol::share_target(1).0;
        let hard = bbc_pool_protocol::share_target(1 << 48).0;
        let easy_hi = host::target_hi64(&easy.to_be_bytes::<32>());
        let hard_hi = host::target_hi64(&hard.to_be_bytes::<32>());
        assert!(easy_hi > hard_hi);
        assert_eq!(easy_hi, u64::MAX);
    }

    #[test]
    fn opencl_feature_builds_progpow_kernel() {
        const {
            assert!(
                cfg!(feature = "opencl"),
                "the default build links the OpenCL backend"
            );
        }
        let params = ChainParams::mainnet();
        let src = kernel::kernel_source(
            Backend::OpenCl,
            &params.progpow,
            0,
            &KernelConfig {
                max_results: 64,
                opencl_group: 256,
            },
        )
        .expect("opencl kernel");
        assert!(src.contains("bbc_progpow_search"));
        assert!(src.contains("__kernel"));
        let inv = gpu_inventory();
        assert!(inv.opencl_linked);
        assert!(!inv.cuda_linked);
        if let Some(err) = &inv.opencl_error {
            assert!(
                !err.contains("plug in bbc-miner-gpu"),
                "stale stub message: {err}"
            );
        }
        match backend_from_name("opencl", 0) {
            Ok(b) => assert_eq!(b.name(), "opencl"),
            Err(e) => {
                let l = e.to_ascii_lowercase();
                assert!(
                    l.contains("opencl") || l.contains("gpu") || l.contains("device"),
                    "{e}"
                );
                assert!(!e.contains("plug in bbc-miner-gpu"), "{e}");
            }
        }
        assert!(backend_from_name("nope", 0).is_err());
        match backend_from_name("cuda", 0) {
            Err(cuda) => assert!(cuda.contains("not linked"), "{cuda}"),
            Ok(_) => panic!("cuda is not linked in the default build"),
        }
    }

    /// Pinned BBC vector (block 0, nonce 0). Same bytes `bbc-pow` and the pool verifier use.
    const HEADER: &str = "ffeeddccbbaa9988776655443322110000112233445566778899aabbccddeeff";
    const MIX: &str = "ddaa3c193a4f81da09aa623873d0ba429d974c89c0f6134aad15092e5209581c";
    const FINAL: &str = "83f711585fd3c53f4e49acc06fc8a68806ce4ca687da6be5a4b941be8948cd6d";

    #[test]
    fn opencl_kernel_matches_verifier_and_cpu_scans_share_range() {
        let params = ChainParams::mainnet();
        let algo = ProgPow094::for_params(&params).unwrap();
        let header_bytes: [u8; 32] = hex::decode(HEADER).unwrap().try_into().unwrap();
        let preimage = Hash32(header_bytes);
        let cpu = algo.evaluate(&preimage, 0, 0).unwrap();
        assert_eq!(hex::encode(cpu.mix_hash.0), MIX);
        assert_eq!(hex::encode(cpu.value.to_be_bytes::<32>()), FINAL);

        let cfg = *algo.config();
        let ctx = progpow::context_for(&cfg, 0).unwrap();
        let src = kernel::kernel_source(
            Backend::OpenCl,
            &params.progpow,
            0,
            &KernelConfig::default(),
        )
        .unwrap();
        let prog = parse_loop(&src).unwrap();
        let (mix, fin) = emulate_hash(&ctx, &prog, &header_bytes, 0).unwrap();
        assert_eq!(hex::encode(mix), MIX);
        assert_eq!(hex::encode(fin), FINAL);

        let mut backend = CpuBackend::new().unwrap();
        let start = 7u64;
        let count = 2u64;
        let all = backend
            .search(
                &preimage,
                0,
                start,
                count,
                U256::MAX,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|c| nonce_in_range(start, count, c.nonce)));
        let winner = all.iter().min_by_key(|c| c.value).unwrap();
        let hits = backend
            .search(
                &preimage,
                0,
                start,
                count,
                winner.value,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(!hits.is_empty());
        assert!(
            hits.iter()
                .all(|c| accept_share(start, count, c.nonce, c.value, winner.value))
        );
        assert!(
            hits.iter()
                .any(|c| c.nonce == winner.nonce && c.mix == winner.mix)
        );
        let outside = backend
            .search(
                &preimage,
                0,
                start + count,
                1,
                U256::MAX,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(outside.len(), 1);
        assert_eq!(outside[0].nonce, start + count);
        assert!(
            !outside
                .iter()
                .any(|c| nonce_in_range(start, count, c.nonce))
        );
    }

    #[test]
    fn cpu_verifier_keeps_full_target_hits_and_drops_misses() {
        let algo = mainnet_verifier().unwrap();
        let header_bytes: [u8; 32] = hex::decode(HEADER).unwrap().try_into().unwrap();
        let preimage = Hash32(header_bytes);
        let cpu = algo.evaluate(&preimage, 0, 0).unwrap();
        let kept = verify_gpu_nonce(&algo, &preimage, 0, 0, 1, 0, cpu.value)
            .unwrap()
            .expect("nonce 0 meets its own hash target");
        assert_eq!(kept.nonce, 0);
        assert_eq!(kept.mix, cpu.mix_hash);
        assert_eq!(kept.value, cpu.value);
        let hard = cpu.value.saturating_sub(U256::from(1u8));
        assert!(
            verify_gpu_nonce(&algo, &preimage, 0, 0, 1, 0, hard)
                .unwrap()
                .is_none(),
            "a hash above the 256-bit target must be dropped"
        );
        assert!(
            verify_gpu_nonce(&algo, &preimage, 0, 1, 1, 0, U256::MAX)
                .unwrap()
                .is_none(),
            "a nonce outside the searched range must be dropped"
        );
    }
}
