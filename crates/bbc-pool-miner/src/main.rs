//! Thin Stratum pool miner. Connects to the pool, mines the assigned nonce partition,
//! and submits shares. The payout address is a `bbc1…` account; the miner holds no key.

use bbc_pool_miner::{MinerConfig, SessionControl, Telemetry, run_session};
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "bbc-pool-miner", about = "BBC Stratum pool miner")]
struct Cli {
    /// Pool host:port.
    #[arg(long, default_value = "127.0.0.1:3333")]
    pool: String,
    /// Mainnet payout address (`bbc1…`).
    #[arg(long)]
    address: String,
    /// Worker name suffix.
    #[arg(long, default_value = "cpu0")]
    worker: String,
    /// cpu | cuda | opencl
    #[arg(long, default_value = "cpu")]
    backend: String,
    /// CPU threads.
    #[arg(long, default_value_t = 1)]
    threads: usize,
    /// GPU device index (`bbc-pool-miner-ui` lists OpenCL devices in this order).
    #[arg(long, default_value_t = 0)]
    device: usize,
    /// Enable TLS to the pool.
    #[arg(long, default_value_t = false)]
    tls: bool,
    /// Optional CA/cert PEM for TLS. When omitted, TLS uses the Mozilla root store.
    #[arg(long)]
    tls_ca: Option<PathBuf>,
    /// Nonces hashed per inner loop.
    #[arg(long, default_value_t = 32)]
    batch: u64,
}

fn main() {
    if !bbc_pool_miner::harden_dll_search() {
        eprintln!("warning: {}", bbc_pool_miner::DLL_HARDEN_FAILED);
    }
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let cfg = MinerConfig {
        pool: cli.pool,
        address: cli.address,
        worker: cli.worker,
        backend: cli.backend,
        threads: cli.threads,
        device: cli.device,
        tls: cli.tls,
        tls_ca: cli.tls_ca,
        batch: cli.batch,
    };
    cfg.validate()?;
    let control = SessionControl::new();
    let telemetry = Telemetry::new(&cfg);
    let tel = telemetry.clone();
    std::thread::spawn(move || {
        let mut last = 0usize;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let logs = tel.logs();
            for ev in logs.iter().skip(last) {
                eprintln!("[{}] {}", ev.level, ev.msg);
            }
            last = logs.len();
            let snap = tel.snapshot();
            if matches!(snap.state.as_str(), "stopped" | "idle" | "error") {
                break;
            }
        }
    });
    run_session(cfg, control, telemetry)
}
