//! Mining backends. The CPU path is complete; GPU kernels plug in through [`MineBackend`].

use bbc_crypto::Hash32;
use bbc_pow::{PowAlgorithm, ProgPow094};
use bbc_types::U256;
use std::sync::Arc;

/// One candidate nonce.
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
    ) -> Result<Vec<Candidate>, String>;

    /// Backend label (`cpu`, `cuda`, `opencl`).
    fn name(&self) -> &'static str {
        "unknown"
    }
}

/// CPU ProgPoW 0.9.4 backend (light cache only). The cache is shared across threads.
#[derive(Clone)]
pub struct CpuBackend {
    algo: Arc<ProgPow094>,
}

impl CpuBackend {
    /// Mainnet ProgPoW verifier.
    pub fn new() -> Result<Self, String> {
        let params = bbc_types::params::ChainParams::mainnet();
        let algo = ProgPow094::for_params(&params).map_err(|e| e.to_string())?;
        Ok(Self {
            algo: Arc::new(algo),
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
    ) -> Result<Vec<Candidate>, String> {
        let mut out = Vec::new();
        let mut nonce = start;
        for _ in 0..count {
            let r = self
                .algo
                .evaluate(preimage, height, nonce)
                .map_err(|e| e.to_string())?;
            if r.value <= target {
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

/// Placeholder GPU backend. Production pools wire CUDA/OpenCL kernels from
/// `bbc-miner-gpu`; this build reports that the device backend is not linked.
pub struct GpuBackendStub {
    kind: &'static str,
}

impl GpuBackendStub {
    /// CUDA stub.
    pub fn cuda() -> Self {
        Self { kind: "cuda" }
    }

    /// OpenCL stub.
    pub fn opencl() -> Self {
        Self { kind: "opencl" }
    }
}

impl MineBackend for GpuBackendStub {
    fn search(
        &mut self,
        _preimage: &Hash32,
        _height: u64,
        _start: u64,
        _count: u64,
        _target: U256,
    ) -> Result<Vec<Candidate>, String> {
        Err(format!(
            "GPU backend `{}` is not linked in this build; use CPU or plug in bbc-miner-gpu kernels",
            self.kind
        ))
    }

    fn name(&self) -> &'static str {
        self.kind
    }
}

/// Build a backend by name. GPU names return the stub until `bbc-miner-gpu` is linked.
pub fn backend_from_name(name: &str) -> Result<Box<dyn MineBackend>, String> {
    match name {
        "cpu" => Ok(Box::new(CpuBackend::new()?)),
        "cuda" => Ok(Box::new(GpuBackendStub::cuda())),
        "opencl" => Ok(Box::new(GpuBackendStub::opencl())),
        other => Err(format!("unknown backend {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_stub_names_and_errors() {
        let mut cuda = GpuBackendStub::cuda();
        assert_eq!(cuda.name(), "cuda");
        let err = cuda
            .search(&Hash32([0u8; 32]), 1, 0, 1, U256::MAX)
            .unwrap_err();
        assert!(err.contains("bbc-miner-gpu"));
        assert!(backend_from_name("nope").is_err());
    }
}
