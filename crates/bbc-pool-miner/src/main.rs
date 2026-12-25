//! Thin Stratum pool miner. Connects to the pool, mines the assigned nonce partition,
//! and submits shares. The payout address is a `bbc1…` account; the miner holds no key.

use bbc_pool_miner::{
    MinerConfig, MinerPrefs, SessionControl, Telemetry, default_data_dir, load_prefs, parse_usage,
    prefs_path, run_session, save_prefs,
};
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
    /// GPU usage percent (10-100). Default: saved setting, or 100.
    #[arg(long, value_parser = clap::value_parser!(u8).range(10..=100))]
    gpu_usage: Option<u8>,
    /// CPU usage percent (10-100). Default: saved setting, or 100.
    #[arg(long, value_parser = clap::value_parser!(u8).range(10..=100))]
    cpu_usage: Option<u8>,
    /// Directory for saved usage prefs. Default: the desktop miner data folder.
    #[arg(long)]
    data_dir: Option<PathBuf>,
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
    let data = cli.data_dir.clone().or_else(default_data_dir);
    let saved = data
        .as_ref()
        .map(|dir| load_prefs(&prefs_path(dir)))
        .unwrap_or_default();
    let gpu_usage = match cli.gpu_usage {
        Some(v) => parse_usage(u32::from(v))?,
        None => saved.gpu_usage,
    };
    let cpu_usage = match cli.cpu_usage {
        Some(v) => parse_usage(u32::from(v))?,
        None => saved.cpu_usage,
    };
    if let Some(dir) = &data {
        let _ = save_prefs(
            &prefs_path(dir),
            &MinerPrefs {
                gpu_usage,
                cpu_usage,
            },
        );
    }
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
        gpu_usage,
        cpu_usage,
    };
    cfg.validate()?;
    eprintln!(
        "GPU usage {}% · CPU usage {}%",
        cfg.gpu_usage, cfg.cpu_usage
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("cli")
    }

    #[test]
    fn cli_parses_gpu_and_cpu_usage_flags() {
        let cli = parse(&[
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "65",
            "--cpu-usage",
            "30",
        ]);
        assert_eq!(cli.gpu_usage, Some(65));
        assert_eq!(cli.cpu_usage, Some(30));
        let omitted = parse(&[
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
        ]);
        assert_eq!(omitted.gpu_usage, None);
        assert_eq!(omitted.cpu_usage, None);
    }

    #[test]
    fn cli_rejects_usage_outside_10_to_100() {
        let low = Cli::try_parse_from([
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "9",
        ]);
        assert!(low.is_err());
        let high = Cli::try_parse_from([
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "101",
        ]);
        assert!(high.is_err());
    }

    #[test]
    fn omitted_cli_usage_loads_saved_prefs() {
        let dir =
            std::env::temp_dir().join(format!("bbc-pool-miner-cli-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        save_prefs(
            &prefs_path(&dir),
            &MinerPrefs {
                gpu_usage: 65,
                cpu_usage: 30,
            },
        )
        .unwrap();
        let loaded = load_prefs(&prefs_path(&dir));
        assert_eq!(loaded.gpu_usage, 65);
        assert_eq!(loaded.cpu_usage, 30);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
