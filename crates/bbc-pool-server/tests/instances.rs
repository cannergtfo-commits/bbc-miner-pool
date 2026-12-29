//! Two pool instances with different configs must not share SQLite state or payout identity.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use bbc_crypto::Address;
use bbc_pool_protocol::encode_mainnet;
use bbc_pool_server::config::Config;
use bbc_pool_server::store::Store;
use std::path::PathBuf;

fn tmp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bbc-pool-inst-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn load_cfg(toml: &str) -> Config {
    let mut cfg: Config = toml::from_str(toml).unwrap();
    cfg.validate().unwrap();
    cfg
}

#[test]
fn two_instances_keep_separate_state_and_payout_identity() {
    let dir_a = tmp_dir("a");
    let dir_b = tmp_dir("b");
    let payout_a = encode_mainnet(&Address([0x11; 32]));
    let payout_b = encode_mainnet(&Address([0x22; 32]));
    let contract_a = encode_mainnet(&Address([0x33; 32]));
    let contract_b = encode_mainnet(&Address([0x44; 32]));
    let miner = encode_mainnet(&Address([0x55; 32]));

    let cfg_a = load_cfg(&format!(
        r#"
        payout_address = "{payout_a}"
        payout_contract = "{contract_a}"
        state_dir = "{}"
        db_path = "pool.sqlite"
        stratum_bind = "127.0.0.1:13333"
        cpu_stratum_bind = "127.0.0.1:13334"
        stats_bind = "127.0.0.1:18080"
        public_host = "pool.example.test"
        pool_name = "BBC Pool"
        pool_fee_bps = 0
        "#,
        dir_a.display()
    ));
    let cfg_b = load_cfg(&format!(
        r#"
        payout_address = "{payout_b}"
        payout_contract = "{contract_b}"
        state_dir = "{}"
        db_path = "pool.sqlite"
        stratum_bind = "127.0.0.1:13335"
        cpu_stratum_bind = "127.0.0.1:13336"
        stats_bind = "127.0.0.1:18081"
        public_host = "pool2.example.test"
        pool_name = "BBC Pool 2"
        worker_namespace = "pool2"
        pool_fee_bps = 10
        fee_address = "{payout_b}"
        "#,
        dir_b.display()
    ));

    assert_ne!(cfg_a.payout_address, cfg_b.payout_address);
    assert_ne!(cfg_a.payout_contract, cfg_b.payout_contract);
    assert_ne!(cfg_a.db_path, cfg_b.db_path);
    assert_ne!(cfg_a.stratum_bind, cfg_b.stratum_bind);
    assert_ne!(cfg_a.stats_bind, cfg_b.stats_bind);
    assert_eq!(cfg_a.pool_fee_bps, 0);
    assert_eq!(cfg_b.pool_fee_bps, 10);
    assert_eq!(cfg_a.fee_recipient(), payout_a);
    assert_eq!(cfg_b.fee_recipient(), payout_b);

    let store_a = Store::open(&cfg_a.db_path).unwrap();
    let store_b = Store::open(&cfg_b.db_path).unwrap();
    store_a
        .insert_share(&miner, "tmpl-a", 1, 8, 10, 1_700_000_000)
        .unwrap();

    let stats_a = store_a.stats(50).unwrap();
    let stats_b = store_b.stats(50).unwrap();
    assert_eq!(stats_a.shares, 1);
    assert_eq!(stats_a.workers, 1);
    assert_eq!(stats_b.shares, 0);
    assert_eq!(stats_b.workers, 0);
    assert!(store_b.recent_shares(10).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}
