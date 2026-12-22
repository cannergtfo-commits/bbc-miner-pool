//! Dashboard and miner-lookup HTTP tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use bbc_crypto::Address;
use bbc_pool_protocol::encode_mainnet;
use bbc_pool_server::Pool;
use bbc_pool_server::config::Config;
use bbc_pool_server::http::{self, MAX_ADDRESS_LEN};
use bbc_pool_server::store::{FoundBlock, Store};
use http_body_util::BodyExt;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bbc-pool-http-{name}-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_file(&dir);
    dir
}

fn test_config(db: PathBuf, payout: &str) -> Config {
    Config {
        rpc_url: "http://127.0.0.1:8645/rpc".into(),
        events_url: "http://127.0.0.1:8645/v1/events".into(),
        payout_address: payout.into(),
        stratum_bind: "127.0.0.1:3333".into(),
        stats_bind: "127.0.0.1:8080".into(),
        db_path: db,
        tls_cert: None,
        tls_key: None,
        payout_threshold: "1000000000000000".into(),
        dry_run_payouts: true,
        start_difficulty: 1,
        min_difficulty: 1,
        max_difficulty: 1u64 << 48,
        vardiff_shares_per_min: 12,
        pplns_window: 2_000,
        payout_contract: None,
        payout_key_file: None,
        poll_ms: 2_000,
        max_connections: 32,
        max_connections_per_ip: 8,
        auth_timeout_secs: 15,
        idle_timeout_secs: 300,
        max_line_bytes: 16 * 1024,
        max_seen_shares: 1024,
        stats_miner_limit: 50,
    }
}

async fn body_text(res: axum::response::Response) -> (axum::http::StatusCode, String) {
    let status = res.status();
    let bytes = res
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn dashboard_stats_and_miner_lookup() {
    let payout = encode_mainnet(&Address([0x42; 32]));
    let miner = encode_mainnet(&Address([0x43; 32]));
    let db = tmp("dash");
    {
        let store = Store::open(&db).unwrap();
        store
            .insert_share(&miner, "tmpl", 1, 4, 10, 1_700_000_000)
            .unwrap();
        store
            .record_found_block(FoundBlock {
                block_id: &"ab".repeat(32),
                height: 10,
                template: "tmpl",
                nonce: 1,
                reward: 50,
                mature_at: 130,
                credits: &[(miner.clone(), 50)],
            })
            .unwrap();
    }
    let pool = Arc::new(Pool::new(test_config(db.clone(), &payout)).unwrap());
    let app = http::router(pool);

    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, html) = body_text(res).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(html.contains("BBC Pool"));
    assert!(html.contains("Beta · AI security-reviewed, not yet independently audited."));
    assert!(html.contains("pool.blazarforce.net:3333"));
    assert!(!html.contains("<script>"));

    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/stats")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, stats) = body_text(res).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(v["pool_fee_percent"], 0);
    assert_eq!(v["stratum"], "pool.blazarforce.net:3333");
    assert!(v["blocks"].as_array().unwrap().len() <= 20);
    assert!(v["miners"].as_array().unwrap().len() <= 50);
    assert!(stats.len() < http::MAX_JSON_BYTES);
    assert!(!stats.contains("payout_key_file"));
    assert!(!stats.contains("pool.seed"));

    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/miner/{miner}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = body_text(res).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["address"], miner);
    assert_eq!(v["immature"], "50");
    assert!(v["payouts"].as_array().unwrap().len() <= 20);

    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/miner/bbc1notavalidaddress")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), axum::http::StatusCode::BAD_REQUEST);

    let long = "a".repeat(MAX_ADDRESS_LEN + 1);
    let res = app
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/miner/{long}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), axum::http::StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_file(&db);
}

#[test]
fn miner_lookup_caps_payouts() {
    let db = tmp("lookup");
    let store = Store::open(&db).unwrap();
    let addr = "bbc1lookup";
    store.insert_share(addr, "t", 1, 2, 1, 100).unwrap();
    let row = store.miner_lookup(addr, 0, 0, 20).unwrap();
    assert!(row.payouts.len() <= 20);
    assert_eq!(row.shares, 1);
    let _ = std::fs::remove_file(&db);
}
