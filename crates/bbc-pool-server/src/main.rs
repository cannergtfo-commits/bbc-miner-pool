//! BBC pool server binary.

use bbc_pool_server::config::Config;
use bbc_pool_server::http;
use bbc_pool_server::{Pool, StratumPort, listen_stratum_on, load_tls, poll_tip, run_payouts};
use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(name = "bbc-pool-server")]
struct Cli {
    /// TOML config path.
    #[arg(long, default_value = "pool.toml")]
    config: std::path::PathBuf,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn apply_tip(pool: &Pool, height: u64, tip_id: Option<&str>) {
    if let Err(e) = pool.refresh_if_needed(height, tip_id) {
        eprintln!("refresh: {e}");
    }
    if let Err(e) = pool.mature(height) {
        eprintln!("mature: {e}");
    }
    if let Err(e) = run_payouts(pool) {
        eprintln!("payouts: {e}");
    }
    if let Err(e) = pool.prune_shares() {
        eprintln!("prune: {e}");
    }
}

async fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    let stats_bind = cfg.stats_bind.clone();
    let stratum_bind = cfg.stratum_bind.clone();
    let cpu_stratum_bind = cfg.cpu_stratum_bind.clone();
    let gpu_port = StratumPort::gpu(&cfg);
    let cpu_port = StratumPort::cpu(&cfg);
    let poll_ms = cfg.poll_ms;
    let tls = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(c), Some(k)) => Some(load_tls(c, k)?),
        (None, None) => None,
        _ => return Err("tls_cert and tls_key must both be set".into()),
    };
    let pool = Arc::new(Pool::new(cfg)?);

    // Initial work fetch via poll so the pool can start even if SSE is down.
    match poll_tip(pool.rpc()) {
        Ok((tip, id)) => apply_tip(&pool, tip, Some(&id)),
        Err(e) => eprintln!("initial tip: {e}"),
    }

    let p_stratum = pool.clone();
    let tls_gpu = tls.clone();
    eprintln!(
        "stratum gpu: {stratum_bind} start_difficulty={}",
        gpu_port.start_difficulty
    );
    std::thread::spawn(move || {
        if let Err(e) = listen_stratum_on(p_stratum, &stratum_bind, tls_gpu, gpu_port) {
            eprintln!("stratum gpu: {e}");
        }
    });

    if !cpu_stratum_bind.is_empty() {
        let p_cpu = pool.clone();
        let tls_cpu = tls;
        eprintln!(
            "stratum cpu/agent: {cpu_stratum_bind} start_difficulty={}",
            cpu_port.start_difficulty
        );
        std::thread::spawn(move || {
            if let Err(e) = listen_stratum_on(p_cpu, &cpu_stratum_bind, tls_cpu, cpu_port) {
                eprintln!("stratum cpu/agent: {e}");
            }
        });
    }

    let p_work = pool.clone();
    std::thread::spawn(move || {
        loop {
            match poll_tip(p_work.rpc()) {
                Ok((h, id)) => apply_tip(&p_work, h, Some(&id)),
                Err(e) => eprintln!("tip: {e}"),
            }
            std::thread::sleep(Duration::from_millis(poll_ms.max(500)));
        }
    });

    let app = http::router(pool);
    let addr: SocketAddr = stats_bind.parse().map_err(|e| format!("stats bind: {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    axum::serve(listener, app)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
