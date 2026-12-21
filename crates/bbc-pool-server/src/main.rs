//! BBC pool server binary.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use bbc_pool_server::config::Config;
use bbc_pool_server::{Pool, listen_stratum, load_tls, poll_tip, run_payouts};
use clap::Parser;
use serde_json::Value;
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
    std::thread::spawn(move || {
        if let Err(e) = listen_stratum(p_stratum, &stratum_bind, tls) {
            eprintln!("stratum: {e}");
        }
    });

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

    let app = Router::new()
        .route("/stats", get(stats))
        .route("/health", get(|| async { "ok" }))
        .with_state(pool);
    let addr: SocketAddr = stats_bind.parse().map_err(|e| format!("stats bind: {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    axum::serve(listener, app)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn stats(State(pool): State<Arc<Pool>>) -> Json<Value> {
    match pool.stats_json() {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({ "error": e })),
    }
}
