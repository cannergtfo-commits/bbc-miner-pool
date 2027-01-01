//! BBC mining pool server library: work, shares, PPLNS, payouts, persistence.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::arithmetic_side_effects
    )
)]

pub mod config;
pub mod fee;
pub mod http;
pub mod keys;
pub mod payout;
pub mod pplns;
pub mod store;
pub mod vardiff;
pub mod work;

use bbc_crypto::Hash32;
use bbc_pool_protocol::difficulty::{hash_meets_target, share_target};
use bbc_pool_protocol::nonce::{self, partition};
use bbc_pool_protocol::payout::{Payout, encode_distribute, total_amount};
use bbc_pool_protocol::rpc::{RpcClient, require_simulate_success};
use bbc_pool_protocol::stratum::{JobNotify, StratumRequest, StratumResponse, encode_line};
use bbc_pool_protocol::{
    MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, MATURITY_BLOCKS, canonical_mainnet, decode_mainnet,
    encode_mainnet, is_zero_address,
};
use bbc_pow::{PowAlgorithm, ProgPow094};
use bbc_sdk::sign;
use bbc_types::encode::Canonical;
use bbc_types::{Action, Amount, TxBody};
use config::Config;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use store::{PayoutBatch, Store};
use work::PoolWork;

/// Maximum malformed JSON lines before disconnect.
const MAX_MALFORMED: u32 = 8;
/// Maximum invalid shares before disconnect.
///
/// `stale job` rejects are not counted: a new block makes in-flight GPU shares stale, and
/// that is not a misbehaving miner.
const MAX_INVALID_SHARES: u32 = 32;
/// Seconds after a vardiff raise during which shares may still meet the difficulty the
/// miner was last told. A fast GPU finishes a batch that was hashed at that difficulty
/// before it can read `mining.set_difficulty`. The floor does not walk up when vardiff
/// doubles several times inside one burst.
const VARDIFF_GRACE_SECS: u64 = 15;
/// Soft `mining.submit` cap per connection per minute. Excess submits are rejected
/// without disconnecting so a vardiff ramp burst cannot kick an honest GPU.
const MAX_SUBMITS_PER_MIN: usize = 180;
/// Hard `mining.submit` cap per connection per minute. Crossing this still disconnects.
const HARD_SUBMITS_PER_MIN: usize = 360;
/// Hashrate averaging window for `/stats` and per-miner lookup.
const HASHRATE_WINDOW_SECS: u64 = 300;
/// Recent payout batches listed by `GET /api/payouts`.
const RECENT_PAYOUTS_LIMIT: u64 = 20;
/// How long the public recent-payouts response is cached.
const PAYOUTS_CACHE_SECS: u64 = 30;
/// Max new `bbc_getTransaction` height lookups per cache refresh.
const PAYOUT_HEIGHT_LOOKUPS_PER_REFRESH: usize = 25;

/// Submitted share fields from `mining.submit`.
struct ShareSubmit<'a> {
    address: &'a str,
    job_id: &'a str,
    nonce: u64,
    mix_hex: &'a str,
    difficulty: u64,
    prev_difficulty: Option<u64>,
    range: nonce::NonceRange,
}

/// Public hostname used when config does not override [`Config::public_host`].
pub const DEFAULT_PUBLIC_HOST: &str = "pool.blazarforce.net";
/// Default GPU / high-hashrate Stratum port.
pub const DEFAULT_GPU_PORT: u16 = 3333;
/// Default CPU / AI-agent Stratum port.
pub const DEFAULT_CPU_PORT: u16 = 3334;

/// Per-listener Stratum settings. GPU and CPU ports share one [`Pool`].
#[derive(Clone, Copy, Debug)]
pub struct StratumPort {
    /// Starting difficulty for a worker this pool has not seen.
    pub start_difficulty: u64,
    /// When set, a stored difficulty above this cap is ignored on authorize.
    pub resume_cap: Option<u64>,
}

impl StratumPort {
    /// GPU / high-hashrate port: resume stored vardiff as today.
    pub fn gpu(cfg: &Config) -> Self {
        Self {
            start_difficulty: cfg.start_difficulty,
            resume_cap: None,
        }
    }

    /// CPU / AI-agent port: lower start difficulty, and do not resume GPU-scale vardiff.
    pub fn cpu(cfg: &Config) -> Self {
        Self {
            start_difficulty: cfg.cpu_start_difficulty,
            resume_cap: Some(vardiff::cpu_resume_cap(cfg.cpu_start_difficulty)),
        }
    }
}

/// Shared pool state.
pub struct Pool {
    /// Config.
    pub cfg: Config,
    rpc: RpcClient,
    store: Store,
    algo: ProgPow094,
    work: Mutex<Option<PoolWork>>,
    job_seq: Mutex<u64>,
    prefixes: Mutex<u32>,
    seen: Mutex<HashSet<(String, u64)>>,
    limiter: Arc<ConnLimiter>,
    /// Cached public recent-payouts response.
    payouts_cache: Mutex<Option<(Instant, Value)>>,
    /// Confirmed payout txid -> inclusion block height (immutable once known).
    payout_heights: Mutex<HashMap<String, u64>>,
}

impl Pool {
    /// Build a pool from config.
    pub fn new(mut cfg: Config) -> Result<Self, String> {
        cfg.validate()?;
        let rpc = RpcClient::connect(&cfg.rpc_url).map_err(|e| e.to_string())?;
        let store = Store::open(&cfg.db_path)?;
        let algo = ProgPow094::for_params(&bbc_types::params::ChainParams::mainnet())
            .map_err(|e| e.to_string())?;
        let limiter = Arc::new(ConnLimiter::new(
            cfg.max_connections,
            cfg.max_connections_per_ip,
        ));
        Ok(Self {
            cfg,
            rpc,
            store,
            algo,
            work: Mutex::new(None),
            job_seq: Mutex::new(1),
            prefixes: Mutex::new(0),
            seen: Mutex::new(HashSet::new()),
            limiter,
            payouts_cache: Mutex::new(None),
            payout_heights: Mutex::new(HashMap::new()),
        })
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Refresh the template if the tip moved or the tip hash changed.
    pub fn refresh_if_needed(&self, tip_height: u64, tip_id: Option<&str>) -> Result<bool, String> {
        let current = self.work.lock().map_err(|_| "work lock")?.clone();
        if !work::tip_changed(current.as_ref(), tip_height, tip_id) {
            return Ok(false);
        }
        let w = work::fetch_work(&self.rpc, &self.cfg.payout_address)?;
        *self.work.lock().map_err(|_| "work lock")? = Some(w);
        self.seen.lock().map_err(|_| "seen lock")?.clear();
        let mut seq = self.job_seq.lock().map_err(|_| "seq lock")?;
        *seq = seq.saturating_add(1);
        Ok(true)
    }

    /// Current work.
    pub fn current_work(&self) -> Option<PoolWork> {
        self.work.lock().ok().and_then(|g| g.clone())
    }

    /// Current job sequence.
    pub fn job_seq(&self) -> u64 {
        self.job_seq.lock().map(|g| *g).unwrap_or(1)
    }

    /// Next nonce prefix for a worker.
    pub fn next_prefix(&self) -> u32 {
        let mut p = self.prefixes.lock().unwrap_or_else(|e| e.into_inner());
        let v = *p;
        *p = p.wrapping_add(1);
        v
    }

    /// Validate a share. Returns whether it met the network target.
    fn check_share(&self, share: ShareSubmit<'_>) -> Result<bool, String> {
        decode_mainnet(share.address).map_err(|e| e.to_string())?;
        let work = self.current_work().ok_or("no current job")?;
        let expect_job = self.job_seq().to_string();
        if share.job_id != expect_job && share.job_id != work.template {
            return Err("stale job".into());
        }
        if !nonce::contains(share.range, share.nonce) {
            return Err("nonce outside assigned partition".into());
        }
        let mix_arr = parse_mix(share.mix_hex)?;
        let out = self
            .algo
            .evaluate(&work.pow_preimage, work.height, share.nonce)
            .map_err(|e| e.to_string())?;
        if out.mix_hash != Hash32(mix_arr) {
            return Err("bad mix".into());
        }
        let credited = credited_difficulty(out.value, share.difficulty, share.prev_difficulty)
            .ok_or("low difficulty share")?;
        {
            let mut seen = self.seen.lock().map_err(|_| "seen")?;
            if seen.len() >= self.cfg.max_seen_shares {
                return Err("share cache full".into());
            }
            if !seen.insert((work.template.clone(), share.nonce)) {
                return Err("duplicate share".into());
            }
        }
        self.store.insert_share(
            share.address,
            &work.template,
            share.nonce,
            credited,
            work.height,
            Self::now(),
        )?;
        let block = hash_meets_target(out.value, work.target);
        if block {
            let mix = hex::encode(out.mix_hash.0);
            let res = self
                .rpc
                .submit_work(&work.template, share.nonce, &mix)
                .map_err(|e| e.to_string())?;
            let status = res.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "accepted" {
                let mut header = work.header.clone();
                header.nonce = share.nonce;
                header.mix_hash = out.mix_hash;
                let block_id = header.id().to_hex();
                let shares = self.store.recent_shares(self.cfg.pplns_window)?;
                let credits = credits_after_fee(
                    work.reward,
                    self.cfg.pool_fee_bps,
                    self.cfg.fee_recipient(),
                    &self.cfg.payout_address,
                    &shares,
                );
                self.store.record_found_block(store::FoundBlock {
                    block_id: &block_id,
                    height: work.height,
                    template: &work.template,
                    nonce: share.nonce,
                    reward: work.reward,
                    mature_at: work.height.saturating_add(MATURITY_BLOCKS),
                    credits: &credits,
                })?;
            }
        }
        Ok(block)
    }

    /// Mature balances at `height` after verifying canonical inclusion.
    pub fn mature(&self, height: u64) -> Result<(), String> {
        let ready = self.store.immature_ready(height, MATURITY_BLOCKS)?;
        for block in ready {
            let v = self
                .rpc
                .get_block(json!(block.height))
                .map_err(|e| e.to_string())?;
            if canonical_match(&v, &block.block_id, &self.cfg.payout_address) {
                self.store.promote_block(&block.block_id)?;
            } else {
                eprintln!(
                    "orphaning block {} at height {}: canonical inclusion mismatch",
                    block.block_id, block.height
                );
                self.store.orphan_block(&block.block_id)?;
            }
        }
        Ok(())
    }

    /// Stats JSON.
    pub fn stats_json(&self) -> Result<Value, String> {
        let s = self.store.stats(self.cfg.stats_miner_limit)?;
        let height = self.current_work().map(|w| w.height).unwrap_or(0);
        let window = HASHRATE_WINDOW_SECS;
        let since = Self::now().saturating_sub(window);
        let diff = self.store.difficulty_since(since)?;
        // Share difficulty `d` targets `floor((2^256-1)/d)`, so expected hashes ≈ d.
        let hashrate = diff / window.max(1);
        let active = self.store.active_workers(Self::now().saturating_sub(300))?;
        Ok(json!({
            "height": height,
            "hashrate_hps": hashrate,
            "workers": s.workers,
            "active_workers": active,
            "shares": s.shares,
            "blocks": s.blocks,
            "miners": s.miners,
            "pool_fee_percent": fee_percent_json(self.cfg.pool_fee_bps),
            "pool_fee_bps": self.cfg.pool_fee_bps,
            "fee_address": self.cfg.fee_recipient(),
            "pool_name": self.cfg.pool_name,
            "pool_tagline": self.cfg.pool_tagline,
            "public_url": self.cfg.public_url,
            "explorer_url": self.cfg.explorer_url,
            "worker_namespace": self.cfg.worker_namespace,
            "payout_threshold": self.cfg.payout_threshold,
            "stratum": self.gpu_endpoint(),
            "stratum_cpu": self.cpu_endpoint(),
            "ports": self.ports_json().get("ports").cloned().unwrap_or(json!([])),
            "maturity_blocks": MATURITY_BLOCKS,
            "status_badge": crate::http::STATUS_BADGE,
        }))
    }

    /// Public recent payout batches (`GET /api/payouts`).
    ///
    /// Served from a short cache so page views do not hit SQLite or the node
    /// repeatedly. Inclusion heights come from `bbc_getTransaction` and are
    /// looked up once per txid, then remembered; at most
    /// `PAYOUT_HEIGHT_LOOKUPS_PER_REFRESH` new lookups run per refresh.
    pub fn payouts_json(&self) -> Result<Value, String> {
        let mut cache = self
            .payouts_cache
            .lock()
            .map_err(|_| "payouts cache lock".to_string())?;
        if let Some((at, v)) = cache.as_ref()
            && at.elapsed() < Duration::from_secs(PAYOUTS_CACHE_SECS)
        {
            return Ok(v.clone());
        }
        let batches = self.store.recent_confirmed_payouts(RECENT_PAYOUTS_LIMIT)?;
        let confirmed = self.store.confirmed_payout_count()?;
        let total_paid = self.store.total_paid_base_units()?;
        let mut heights = self
            .payout_heights
            .lock()
            .map_err(|_| "payout heights lock".to_string())?;
        let mut lookups = 0usize;
        let mut rows = Vec::with_capacity(batches.len());
        for b in &batches {
            let mut block: Option<u64> = None;
            if let Some(txid) = b.txid.as_deref() {
                if let Some(h) = heights.get(txid) {
                    block = Some(*h);
                } else if lookups < PAYOUT_HEIGHT_LOOKUPS_PER_REFRESH {
                    lookups += 1;
                    if let Ok(tx) = self.rpc.get_transaction(txid)
                        && let Some(h) = tx.get("height").and_then(Value::as_u64)
                    {
                        heights.insert(txid.to_string(), h);
                        block = Some(h);
                    }
                }
            }
            rows.push(json!({
                "batch_id": b.batch_id,
                "time": b.created_at,
                "block": block,
                "txid": b.txid,
                "miners": b.miners,
                "total": b.total,
            }));
        }
        // Bound the height map: only recent txids matter.
        if heights.len() > 512 {
            let keep: HashSet<&str> = batches.iter().filter_map(|b| b.txid.as_deref()).collect();
            heights.retain(|k, _| keep.contains(k.as_str()));
        }
        let last_time = batches.first().map(|b| b.created_at);
        let v = json!({
            "payouts": rows,
            "count": batches.len(),
            "confirmed_batches": confirmed,
            "total_paid": total_paid.to_string(),
            "last_payout_time": last_time,
            "payout_contract": self.cfg.payout_contract,
            "explorer_url": self.cfg.explorer_url,
            "generated_at": Self::now(),
            "cache_seconds": PAYOUTS_CACHE_SECS,
        });
        *cache = Some((Instant::now(), v.clone()));
        Ok(v)
    }

    /// Minimal HTML text/attribute escaping for config values placed in the dashboard.
    fn html_escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#39;"),
                _ => out.push(c),
            }
        }
        out
    }

    /// Dashboard HTML with this instance's fee, name, Stratum endpoints and
    /// the link to the other BBC pool filled in from config, so the page is
    /// correct before (or without) JavaScript.
    pub fn dashboard_html(&self, template: &str) -> String {
        let fee_pct = fee::fee_percent_string(self.cfg.pool_fee_bps);
        let miner2_copy = if self.cfg.pool_fee_bps > 0 {
            format!(
                "Mine Blazar Bot Chain (BBC) on this {fee_pct}% fee pool (the {fee_pct}% fee stays on the pool payout wallet to cover payout gas) with Windows or Linux. CPU mining is easy to start, slow to earn."
            )
        } else {
            "Mine Blazar Bot Chain (BBC) on this 0% fee pool with Windows or Linux. CPU mining is easy to start, slow to earn.".to_string()
        };
        let footer_copy = if self.cfg.pool_fee_bps > 0 {
            format!(
                "Blazar Bot Chain (BBC) mining pool for beta mainnet. {fee_pct}% pool fee (covers payout gas). CPU mining is easy to start, slow to earn. Beta · AI security-reviewed, not yet independently audited."
            )
        } else {
            "Blazar Bot Chain (BBC) mining pool for beta mainnet. 0% pool fee. CPU mining is easy to start, slow to earn. Beta · AI security-reviewed, not yet independently audited.".to_string()
        };
        let gpu = self.gpu_endpoint();
        let gpu_port = port_number(&gpu, DEFAULT_GPU_PORT).to_string();
        let cpu = self.cpu_endpoint();
        let (cpu_endpoint, cpu_port, cpu_hidden) = match &cpu {
            Some(c) => (c.clone(), port_number(c, DEFAULT_CPU_PORT).to_string(), ""),
            None => (String::new(), String::new(), " hidden"),
        };
        let host = self.cfg.public_host.trim().to_ascii_lowercase();
        let other_pool = if host.starts_with("pool2.") || self.cfg.pool_name.trim() == "BBC Pool 2"
        {
            r#"Also: <a href="https://pool.blazarforce.net">Pool #1 · 0% fee</a>"#
        } else {
            r#"Also: <a href="https://pool2.blazarforce.net">Pool #2 · 0.1% fee</a>"#
        };
        let tagline = if self.cfg.pool_tagline.trim().is_empty() {
            "Blazar Bot Chain (BBC)".to_string()
        } else {
            self.cfg.pool_tagline.clone()
        };
        template
            .replace("{{POOL_NAME}}", &Self::html_escape(&self.cfg.pool_name))
            .replace("{{POOL_TAGLINE}}", &Self::html_escape(&tagline))
            .replace("{{GPU_PORT}}", &gpu_port)
            .replace("{{GPU_ENDPOINT}}", &Self::html_escape(&gpu))
            .replace("{{CPU_PORT}}", &cpu_port)
            .replace("{{CPU_ENDPOINT}}", &Self::html_escape(&cpu_endpoint))
            .replace("{{CPU_HIDDEN}}", cpu_hidden)
            .replace("{{FEE_PERCENT}}", &fee_pct)
            .replace("{{MINER2_COPY}}", &Self::html_escape(&miner2_copy))
            .replace("{{FOOTER_COPY}}", &Self::html_escape(&footer_copy))
            .replace("{{OTHER_POOL_HTML}}", other_pool)
    }

    pub fn gpu_endpoint(&self) -> String {
        advertised_endpoint(
            &self.cfg.public_host,
            &self.cfg.stratum_bind,
            DEFAULT_GPU_PORT,
        )
    }

    /// Advertised CPU / AI-agent Stratum endpoint, if that port is enabled.
    pub fn cpu_endpoint(&self) -> Option<String> {
        if self.cfg.cpu_port_enabled() {
            Some(advertised_endpoint(
                &self.cfg.public_host,
                &self.cfg.cpu_stratum_bind,
                DEFAULT_CPU_PORT,
            ))
        } else {
            None
        }
    }

    /// Machine-readable Stratum ports for the dashboard, `/stats`, and `/api/ports`.
    pub fn ports_json(&self) -> Value {
        let mut ports = vec![port_entry(
            &self.cfg,
            "gpu",
            "GPU / High Hashrate",
            &["gpu", "high-hashrate"],
            &self.gpu_endpoint(),
            self.cfg.start_difficulty,
            "opencl",
        )];
        if let Some(endpoint) = self.cpu_endpoint() {
            ports.push(port_entry(
                &self.cfg,
                "cpu",
                "CPU / AI Agents",
                &["cpu", "agent"],
                &endpoint,
                self.cfg.cpu_start_difficulty,
                "cpu",
            ));
        }
        json!({
            "host": self.cfg.public_host,
            "ports": ports,
        })
    }

    /// Plain-text discovery document for agents (`GET /llms.txt`).
    pub fn llms_txt(&self) -> String {
        let gpu = self.gpu_endpoint();
        let fee_pct = fee::fee_percent_string(self.cfg.pool_fee_bps);
        let mut out = format!(
            "# {}\n\
             > {} mining pool. {}% fee. Stratum v1 over TCP.\n\
             \n\
             ## Connect\n",
            self.cfg.pool_name, self.cfg.pool_tagline, fee_pct
        );
        out.push_str(&format!(
            "- GPU / high hashrate: {gpu} (start difficulty {})\n",
            self.cfg.start_difficulty
        ));
        if let Some(cpu) = self.cpu_endpoint() {
            out.push_str(&format!(
                "- CPU / AI agents: {cpu} (start difficulty {})\n",
                self.cfg.cpu_start_difficulty
            ));
            out.push_str("\n## CPU / AI agent mining\n");
            out.push_str(&format!(
                "bbc-pool-miner --pool {cpu} --address bbc1YOURADDRESS --backend cpu\n"
            ));
        }
        out.push_str("\n## GPU mining\n");
        out.push_str(&format!(
            "bbc-pool-miner --pool {gpu} --address bbc1YOURADDRESS --backend opencl --device 0\n"
        ));
        out.push_str(
            "\n## API\n\
             - GET /stats\n\
             - GET /api/stats\n\
             - GET /api/ports\n\
             - GET /api/miner/<bbc1...>\n\
             - GET /llms.txt\n\
             - GET /health\n",
        );
        out
    }

    /// Bounded read-only miner lookup.
    pub fn miner_json(&self, raw_address: &str) -> Result<Value, String> {
        if raw_address.len() > 128 {
            return Err("address too long".into());
        }
        let canonical = authorize_miner(raw_address, self.cfg.payout_contract.as_deref())?;
        let window = HASHRATE_WINDOW_SECS;
        let now = Self::now();
        let mut row = self.store.miner_lookup(
            &canonical,
            now.saturating_sub(window),
            now.saturating_sub(300),
            20,
        )?;
        row.hashrate_hps /= window.max(1);
        serde_json::to_value(row).map_err(|e| e.to_string())
    }

    /// MiningCore-compatible pool listing for trackers such as MiningPoolStats
    /// (`GET /api/pools`). Every number comes from live pool or node state.
    pub fn pools_json(&self) -> Result<Value, String> {
        let window = HASHRATE_WINDOW_SECS;
        let since = Self::now().saturating_sub(window);
        let diff_sum = self.store.difficulty_since(since)?;
        // Same estimate as `/api/stats`: share difficulty d is about the expected hashes.
        let pool_hashrate = diff_sum / window.max(1);
        let shares = self.store.shares_count_since(since)?;
        let shares_per_second = shares as f64 / window.max(1) as f64;
        let connected = self.store.active_workers(Self::now().saturating_sub(300))?;
        let total_blocks = self.store.found_block_count()?;
        let total_paid = base_units_to_bbc(self.store.total_paid_base_units()?);

        let work = self.current_work();
        // A template's height is tip + 1.
        let tip_height = work.as_ref().map(|w| w.height.saturating_sub(1));
        let net_difficulty = work.as_ref().and_then(|w| difficulty_from_target(w.target));

        // Network hashrate = difficulty / average block time over recent blocks,
        // the same definition the explorer uses. Null when it cannot be measured.
        let mut network_hashrate: Option<f64> = None;
        let mut avg_block_time: Option<f64> = None;
        if let (Some(tip), Some(d)) = (tip_height, net_difficulty)
            && let Some(avg) = self.recent_avg_block_time(tip, NETWORK_WINDOW_BLOCKS)
        {
            avg_block_time = Some(avg);
            if avg > 0.0 {
                network_hashrate = Some(d / avg);
            }
        }

        let gpu_port = port_number(&self.gpu_endpoint(), DEFAULT_GPU_PORT);
        let vardiff = json!({
            "minDiff": self.cfg.min_difficulty,
            "maxDiff": self.cfg.max_difficulty,
        });
        let mut ports = serde_json::Map::new();
        ports.insert(
            gpu_port.to_string(),
            json!({
                "name": "GPU",
                "difficulty": self.cfg.start_difficulty,
                "varDiff": vardiff,
            }),
        );
        if let Some(cpu) = self.cpu_endpoint() {
            let cpu_port = port_number(&cpu, DEFAULT_CPU_PORT);
            ports.insert(
                cpu_port.to_string(),
                json!({
                    "name": "CPU / AI Agents",
                    "difficulty": self.cfg.cpu_start_difficulty,
                    "varDiff": vardiff,
                }),
            );
        }

        let threshold: u128 = self.cfg.payout_threshold.trim().parse().unwrap_or(0);
        let pool = json!({
            "id": "bbc1",
            "coin": {
                "type": "BBC",
                "name": "Blazar Bot Chain",
                "family": "progpow",
                "algorithm": "ProgPoW",
            },
            "ports": Value::Object(ports),
            "paymentProcessing": {
                "enabled": !self.cfg.dry_run_payouts,
                "minimumPayment": base_units_to_bbc(threshold),
                "payoutScheme": "PPLNS",
            },
            "poolFeePercent": fee_percent_json(self.cfg.pool_fee_bps),
            "poolFeeBps": self.cfg.pool_fee_bps,
            "poolStats": {
                "connectedMiners": connected,
                "poolHashrate": pool_hashrate,
                "poolHashRate": pool_hashrate,
                "sharesPerSecond": shares_per_second,
                "hashrateWindowSeconds": window,
            },
            "networkStats": {
                "networkHashrate": network_hashrate,
                "networkHashRate": network_hashrate,
                "networkDifficulty": net_difficulty,
                "blockHeight": tip_height,
                "averageBlockTimeSeconds": avg_block_time,
            },
            "totalBlocks": total_blocks,
            "totalPaid": total_paid,
            "status": crate::http::STATUS_BADGE,
        });
        Ok(json!({ "pools": [pool] }))
    }

    /// Average seconds per block over the last `span` blocks ending at `tip`.
    fn recent_avg_block_time(&self, tip: u64, span: u64) -> Option<f64> {
        if tip == 0 || span == 0 {
            return None;
        }
        let start = tip.saturating_sub(span).max(1);
        if start >= tip {
            return None;
        }
        let newest = self.rpc.get_block(json!(tip)).ok()?;
        let oldest = self.rpc.get_block(json!(start)).ok()?;
        let t_new = newest.get("timestamp").and_then(Value::as_u64)?;
        let t_old = oldest.get("timestamp").and_then(Value::as_u64)?;
        let dt = t_new.checked_sub(t_old)?;
        if dt == 0 {
            return None;
        }
        Some(dt as f64 / (tip - start) as f64)
    }

    /// Store handle for payouts.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// RPC handle.
    pub fn rpc(&self) -> &RpcClient {
        &self.rpc
    }

    /// Drop old shares while retaining the PPLNS window.
    pub fn prune_shares(&self) -> Result<(), String> {
        let keep = self.cfg.pplns_window.saturating_mul(2).max(1);
        let older_than = Self::now().saturating_sub(3600);
        self.store.prune_shares(older_than, keep)
    }

    /// Install a work template in tests without talking to a node.
    #[cfg(test)]
    pub fn install_test_work(&self, work: PoolWork) -> Result<(), String> {
        *self.work.lock().map_err(|_| "work lock")? = Some(work);
        self.seen.lock().map_err(|_| "seen lock")?.clear();
        Ok(())
    }
}

/// Blocks used to average network block time for `/api/pools`.
const NETWORK_WINDOW_BLOCKS: u64 = 60;

/// Base units (18 decimals) to BBC as a JSON number.
fn base_units_to_bbc(v: u128) -> f64 {
    v as f64 / 1e18
}

/// Fee percent as a JSON number. `0` bps stays the integer `0` so existing clients
/// keep seeing the same value.
fn fee_percent_json(bps: u16) -> Value {
    if bps == 0 {
        json!(0)
    } else {
        json!(f64::from(bps) / 100.0)
    }
}

/// Network difficulty (expected hashes per block) from a target:
/// `floor((2^256 - 1) / target)`, matching the share-difficulty definition.
fn difficulty_from_target(target: bbc_types::U256) -> Option<f64> {
    if target.is_zero() {
        return None;
    }
    let d = bbc_types::U256::MAX / target;
    let s = d.to_string();
    s.parse::<f64>().ok()
}

/// `host:port` advertised to miners. Port `0` (ephemeral bind) falls back to `fallback_port`.
pub fn advertised_endpoint(host: &str, bind: &str, fallback_port: u16) -> String {
    let port = bind
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(fallback_port);
    format!("{host}:{port}")
}

fn port_number(endpoint: &str, fallback: u16) -> u16 {
    endpoint
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
        .unwrap_or(fallback)
}

fn port_entry(
    cfg: &Config,
    role: &str,
    label: &str,
    aliases: &[&str],
    endpoint: &str,
    start_difficulty: u64,
    backend: &str,
) -> Value {
    let fallback = if role == "cpu" {
        DEFAULT_CPU_PORT
    } else {
        DEFAULT_GPU_PORT
    };
    json!({
        "role": role,
        "aliases": aliases,
        "label": label,
        "host": endpoint.rsplit_once(':').map(|(h, _)| h).unwrap_or(endpoint),
        "port": port_number(endpoint, fallback),
        "endpoint": endpoint,
        "start_difficulty": start_difficulty,
        "min_difficulty": cfg.min_difficulty,
        "max_difficulty": cfg.max_difficulty,
        "backend": backend,
        "miner_example": format!(
            "bbc-pool-miner --pool {endpoint} --address bbc1… --backend {backend}{}",
            if backend == "opencl" { " --device 0" } else { "" }
        ),
    })
}

/// Parse a 32-byte mix hash. Rejects bad hex before any share cache insert.
pub fn parse_mix(mix_hex: &str) -> Result<[u8; 32], String> {
    let mix_bytes = hex::decode(mix_hex.strip_prefix("0x").unwrap_or(mix_hex))
        .map_err(|_| "bad mix".to_string())?;
    mix_bytes.try_into().map_err(|_| "mix length".to_string())
}

/// Difficulty to credit: current, or the last announced difficulty during the vardiff grace window.
pub fn credited_difficulty(
    value: bbc_types::U256,
    current: u64,
    previous: Option<u64>,
) -> Option<u64> {
    if hash_meets_target(value, share_target(current).0) {
        return Some(current.max(1));
    }
    if let Some(prev) = previous
        && prev != current
        && hash_meets_target(value, share_target(prev).0)
    {
        return Some(prev.max(1));
    }
    None
}

/// Payout address from a Stratum user name. Optional `namespace.` prefix is stripped.
pub fn authorize_user<'a>(user: &'a str, namespace: &str) -> &'a str {
    let rest = if !namespace.is_empty() {
        user.strip_prefix(namespace)
            .and_then(|s| s.strip_prefix('.'))
            .unwrap_or(user)
    } else {
        user
    };
    rest.split('.').next().unwrap_or(rest)
}

/// Apply the pool fee, then PPLNS-split the remainder. Fee stays on the payout wallet
/// when `fee_address == payout_address`; otherwise it is credited to `fee_address`.
pub fn credits_after_fee(
    reward: u128,
    bps: u16,
    fee_address: &str,
    payout_address: &str,
    shares: &[(String, u64)],
) -> Vec<(String, u128)> {
    let (fee, miner_reward) = fee::split_reward(reward, bps);
    let mut credits: Vec<(String, u128)> = pplns::split(miner_reward, shares)
        .into_iter()
        .map(|c| (c.address, c.amount))
        .collect();
    if fee > 0 && fee_address != payout_address {
        if let Some((_, amount)) = credits.iter_mut().find(|(a, _)| a == fee_address) {
            *amount = amount.saturating_add(fee);
        } else {
            credits.push((fee_address.to_string(), fee));
        }
    }
    credits
}

/// Canonicalize and reject zero / payout-contract miner addresses.
pub fn authorize_miner(raw: &str, payout_contract: Option<&str>) -> Result<String, String> {
    let (addr, canonical) = canonical_mainnet(raw).map_err(|e| e.to_string())?;
    if is_zero_address(&addr) {
        return Err("zero address".into());
    }
    if let Some(contract) = payout_contract {
        let (c, _) = canonical_mainnet(contract).map_err(|e| e.to_string())?;
        if c == addr {
            return Err("payout contract address".into());
        }
    }
    Ok(canonical)
}

fn canonical_match(block: &Value, block_id: &str, payout_address: &str) -> bool {
    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
    if work::normalize_id(id) != work::normalize_id(block_id) {
        return false;
    }
    let Ok(payout) = decode_mainnet(payout_address) else {
        return false;
    };
    let Some(outs) = block
        .get("coinbase")
        .and_then(|c| c.get("outputs"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    if outs.is_empty() {
        return false;
    }
    outs.iter().all(|o| {
        o.get("address")
            .and_then(Value::as_str)
            .and_then(|s| decode_mainnet(s).ok())
            == Some(payout)
    })
}

fn current_notify(pool: &Pool, range: nonce::NonceRange) -> Option<JobNotify> {
    let w = pool.current_work()?;
    Some(JobNotify {
        job_id: pool.job_seq().to_string(),
        template: w.template,
        pow_preimage: w.pow_preimage.to_hex(),
        height: w.height,
        target: bbc_pool_protocol::difficulty::target_hex(w.target),
        nonce_start: range.start,
        nonce_count: range.count,
        clean_jobs: true,
    })
}

struct StratumSession {
    authorized: Option<String>,
    start_difficulty: u64,
    resume_cap: Option<u64>,
    difficulty: u64,
    sent_difficulty: Option<u64>,
    /// Lowest difficulty still accepted for in-flight shares. This is the difficulty last
    /// sent to the miner, not the previous internal vardiff step.
    grace_difficulty: Option<u64>,
    /// Unix seconds when [`Self::grace_difficulty`] stops applying.
    grace_until: Option<u64>,
    range: nonce::NonceRange,
    last_job: u64,
    share_times: VecDeque<u64>,
    submit_times: VecDeque<u64>,
    malformed: u32,
    invalid_shares: u32,
    authorized_once: bool,
    /// Unix seconds when this Stratum connection started.
    connected_at: u64,
    /// Unix seconds of the last vardiff change. Starts at [`Self::connected_at`].
    last_adjust_at: u64,
    /// Unix seconds when the current share-rate window was anchored.
    window_start: u64,
}

/// Difficulty a share may still be credited at, if the grace window is open.
fn grace_floor(session: &StratumSession, now: u64) -> Option<u64> {
    let (Some(diff), Some(until)) = (session.grace_difficulty, session.grace_until) else {
        return None;
    };
    if now >= until || diff == session.difficulty {
        None
    } else {
        Some(diff)
    }
}

/// Count timestamps that still belong to the current vardiff window.
fn window_count(times: &VecDeque<u64>, window_start: u64, now: u64) -> u64 {
    times
        .iter()
        .filter(|t| **t >= window_start && now.saturating_sub(**t) <= vardiff::VARDIFF_WINDOW_SECS)
        .count() as u64
}

/// Raise or lower vardiff. The grace floor stays at the last difficulty announced to the
/// miner until [`VARDIFF_GRACE_SECS`] elapses, so a burst of shares hashed before the
/// client saw `mining.set_difficulty` is not rejected as `low difficulty`. Any change
/// re-anchors the measurement window so difficulty cannot step again on the same sample.
fn apply_vardiff(session: &mut StratumSession, next: u64, now: u64) {
    if next == session.difficulty {
        return;
    }
    if next > session.difficulty {
        let open = session.grace_until.is_some_and(|until| now < until);
        if !open {
            let floor = session.sent_difficulty.unwrap_or(session.difficulty);
            session.grace_difficulty = Some(floor.min(session.difficulty));
            session.grace_until = Some(now.saturating_add(VARDIFF_GRACE_SECS));
        }
    }
    session.difficulty = next;
    session.last_adjust_at = now;
    session.window_start = now;
    session.share_times.clear();
}

/// Retarget vardiff from the shares and submits observed since the window was anchored.
fn retarget_vardiff(session: &mut StratumSession, pool: &Pool, now: u64) {
    let observed = window_count(&session.share_times, session.window_start, now).max(window_count(
        &session.submit_times,
        session.window_start,
        now,
    ));
    let next = vardiff::next_difficulty(vardiff::VardiffSample {
        current: session.difficulty,
        shares_in_window: observed,
        window_elapsed_secs: now.saturating_sub(session.window_start),
        since_connect_secs: now.saturating_sub(session.connected_at),
        since_adjust_secs: now.saturating_sub(session.last_adjust_at),
        target_shares_per_min: pool.cfg.vardiff_shares_per_min,
        min_difficulty: pool.cfg.min_difficulty,
        max_difficulty: pool.cfg.max_difficulty,
    });
    apply_vardiff(session, next, now);
}

/// Count a rejected share toward the disconnect limit.
///
/// Stale jobs and low-difficulty shares are rejected but not strikes. A new block and a
/// vardiff step both leave a fast GPU holding shares that were valid when hashed. The
/// submit rate limit still caps a client that keeps sending them.
fn note_rejected_share(session: &mut StratumSession, reason: &str) -> Result<(), String> {
    if reason != "stale job" && reason != "low difficulty share" {
        session.invalid_shares = session.invalid_shares.saturating_add(1);
        if session.invalid_shares >= MAX_INVALID_SHARES {
            return Err("too many invalid shares".into());
        }
    }
    Ok(())
}

fn handle_stratum(
    pool: &Pool,
    req: &StratumRequest,
    session: &mut StratumSession,
) -> Result<Option<StratumResponse>, String> {
    match req.method.as_str() {
        "mining.subscribe" => Ok(Some(StratumResponse {
            id: req.id.clone(),
            result: Some(json!([
                [["mining.notify", "bbc-pool"]],
                "00",
                0,
                {
                    "pool_name": pool.cfg.pool_name,
                    "pool_fee_bps": pool.cfg.pool_fee_bps,
                    "pool_fee_percent": fee::fee_percent_string(pool.cfg.pool_fee_bps),
                    "worker_namespace": pool.cfg.worker_namespace,
                }
            ])),
            error: None,
        })),
        "mining.authorize" => {
            if session.authorized_once {
                return Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([24, "already authorized", Value::Null])),
                }));
            }
            let user = req.params.first().and_then(Value::as_str).unwrap_or("");
            let addr = authorize_user(user, &pool.cfg.worker_namespace);
            match authorize_miner(addr, pool.cfg.payout_contract.as_deref()) {
                Ok(canonical) => {
                    session.authorized_once = true;
                    let stored = pool.store.worker_difficulty(&canonical).ok().flatten();
                    session.difficulty = vardiff::resume_difficulty_capped(
                        stored,
                        session.start_difficulty,
                        pool.cfg.min_difficulty,
                        pool.cfg.max_difficulty,
                        session.resume_cap,
                    );
                    let _ = pool
                        .store
                        .touch_worker(&canonical, session.difficulty, Pool::now());
                    session.authorized = Some(canonical);
                    Ok(Some(StratumResponse {
                        id: req.id.clone(),
                        result: Some(json!(true)),
                        error: None,
                    }))
                }
                Err(e) => Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([24, e, Value::Null])),
                })),
            }
        }
        "mining.submit" => {
            let Some(addr) = session.authorized.clone() else {
                return Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([24, "unauthorized", Value::Null])),
                }));
            };
            let now = Pool::now();
            session.submit_times.push_back(now);
            while session
                .submit_times
                .front()
                .is_some_and(|t| now.saturating_sub(*t) > 60)
            {
                session.submit_times.pop_front();
            }
            if session.submit_times.len() > HARD_SUBMITS_PER_MIN {
                return Err("submit rate limit".into());
            }
            if session.submit_times.len() > MAX_SUBMITS_PER_MIN {
                // Count the burst toward vardiff so difficulty still climbs, then reject
                // this submit without disconnecting.
                retarget_vardiff(session, pool, now);
                let _ = pool.store.touch_worker(&addr, session.difficulty, now);
                return Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([23, "submit rate limit", Value::Null])),
                }));
            }
            let job = req.params.get(1).and_then(Value::as_str).unwrap_or("");
            let nonce = req
                .params
                .get(2)
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0);
            let mix = req.params.get(3).and_then(Value::as_str).unwrap_or("");
            match pool.check_share(ShareSubmit {
                address: &addr,
                job_id: job,
                nonce,
                mix_hex: mix,
                difficulty: session.difficulty,
                prev_difficulty: grace_floor(session, now),
                range: session.range,
            }) {
                Ok(_) => {
                    session.share_times.push_back(now);
                    while session
                        .share_times
                        .front()
                        .is_some_and(|t| now.saturating_sub(*t) > 60)
                    {
                        session.share_times.pop_front();
                    }
                    retarget_vardiff(session, pool, now);
                    let _ = pool.store.touch_worker(&addr, session.difficulty, now);
                    Ok(Some(StratumResponse {
                        id: req.id.clone(),
                        result: Some(json!(true)),
                        error: None,
                    }))
                }
                Err(e) => {
                    note_rejected_share(session, &e)?;
                    Ok(Some(StratumResponse {
                        id: req.id.clone(),
                        result: Some(json!(false)),
                        error: Some(json!([23, e, Value::Null])),
                    }))
                }
            }
        }
        _ => Ok(Some(StratumResponse {
            id: req.id.clone(),
            result: None,
            error: Some(json!([20, "unknown method", Value::Null])),
        })),
    }
}

fn write_json<S: Write>(stream: &mut S, v: &impl serde::Serialize) -> Result<(), String> {
    let line = encode_line(v).map_err(|e| e.to_string())?;
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

fn send_difficulty<S: Write>(stream: &mut S, difficulty: u64) -> Result<(), String> {
    write_json(
        stream,
        &json!({
            "id": null,
            "method": "mining.set_difficulty",
            "params": [difficulty],
        }),
    )
}

fn push_job<S: Write>(
    pool: &Pool,
    stream: &mut S,
    session: &mut StratumSession,
) -> Result<(), String> {
    // Announce difficulty before the job so a reconnecting GPU never starts at difficulty 1.
    if session.sent_difficulty != Some(session.difficulty) {
        send_difficulty(stream, session.difficulty)?;
        session.sent_difficulty = Some(session.difficulty);
    }
    let seq = pool.job_seq();
    if seq != session.last_job {
        let Some(job) = current_notify(pool, session.range) else {
            return Ok(());
        };
        write_json(
            stream,
            &json!({
                "id": null,
                "method": "mining.notify",
                "params": job.to_params(),
            }),
        )?;
        session.last_job = seq;
        session.grace_difficulty = None;
        session.grace_until = None;
        return Ok(());
    }
    Ok(())
}

/// Serve one Stratum connection (plain TCP or TLS) using the GPU port defaults.
pub fn serve_stratum_io<S: Read + Write>(pool: Arc<Pool>, stream: S) -> Result<(), String> {
    let port = StratumPort::gpu(&pool.cfg);
    serve_stratum_io_on(pool, stream, port)
}

/// Serve one Stratum connection with explicit per-port difficulty.
pub fn serve_stratum_io_on<S: Read + Write>(
    pool: Arc<Pool>,
    mut stream: S,
    port: StratumPort,
) -> Result<(), String> {
    let mut buf = Vec::new();
    let prefix = pool.next_prefix();
    let start = vardiff::clamp_difficulty(
        port.start_difficulty,
        pool.cfg.min_difficulty,
        pool.cfg.max_difficulty,
    );
    let connected_at = Pool::now();
    let mut session = StratumSession {
        authorized: None,
        start_difficulty: start,
        resume_cap: port.resume_cap,
        difficulty: start,
        sent_difficulty: None,
        grace_difficulty: None,
        grace_until: None,
        range: partition(prefix),
        last_job: 0,
        share_times: VecDeque::new(),
        submit_times: VecDeque::new(),
        malformed: 0,
        invalid_shares: 0,
        authorized_once: false,
        connected_at,
        last_adjust_at: connected_at,
        window_start: connected_at,
    };
    let mut tmp = [0u8; 2048];
    let started = Instant::now();
    let mut last_activity = Instant::now();
    let auth_timeout = Duration::from_secs(pool.cfg.auth_timeout_secs);
    let idle_timeout = Duration::from_secs(pool.cfg.idle_timeout_secs);
    let max_line = pool.cfg.max_line_bytes;
    loop {
        if session.authorized.is_none() && started.elapsed() > auth_timeout {
            return Err("auth timeout".into());
        }
        if last_activity.elapsed() > idle_timeout {
            return Err("idle timeout".into());
        }
        match stream.read(&mut tmp) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                last_activity = Instant::now();
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                if session.authorized.is_some() {
                    push_job(&pool, &mut stream, &mut session)?;
                }
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
        if buf.len() > max_line {
            return Err("stratum buffer".into());
        }
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            if i + 1 > max_line {
                return Err("stratum line too long".into());
            }
            let line: Vec<u8> = buf.drain(..=i).collect();
            let text = String::from_utf8_lossy(&line);
            let req: StratumRequest = match serde_json::from_str(text.trim()) {
                Ok(r) => r,
                Err(_) => {
                    session.malformed = session.malformed.saturating_add(1);
                    if session.malformed >= MAX_MALFORMED {
                        return Err("too many malformed messages".into());
                    }
                    continue;
                }
            };
            let resp = handle_stratum(&pool, &req, &mut session)?;
            if let Some(r) = resp {
                write_json(&mut stream, &r)?;
            }
            if session.authorized.is_some() {
                push_job(&pool, &mut stream, &mut session)?;
            }
        }
    }
}

/// Handle one Stratum TCP connection (plain) using the GPU port defaults.
pub fn serve_stratum_conn(pool: Arc<Pool>, stream: TcpStream) -> Result<(), String> {
    serve_stratum_io(pool, stream)
}

/// Handle one Stratum TCP connection with explicit per-port difficulty.
pub fn serve_stratum_conn_on(
    pool: Arc<Pool>,
    stream: TcpStream,
    port: StratumPort,
) -> Result<(), String> {
    serve_stratum_io_on(pool, stream, port)
}

/// Load a rustls server config from PEM files.
#[allow(deprecated)]
pub fn load_tls(
    cert: &std::path::Path,
    key: &std::path::Path,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let cert_file = std::fs::File::open(cert).map_err(|e| format!("tls cert: {e}"))?;
    let key_file = std::fs::File::open(key).map_err(|e| format!("tls key: {e}"))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut std::io::BufReader::new(cert_file))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("tls cert parse: {e}"))?;
    let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(key_file))
        .map_err(|e| format!("tls key parse: {e}"))?
        .ok_or("tls key missing")?;
    let cfg = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|e| e.to_string())?;
    Ok(Arc::new(cfg))
}

struct ConnLimiter {
    global: AtomicUsize,
    per_ip: Mutex<HashMap<IpAddr, usize>>,
    max_global: usize,
    max_per_ip: usize,
}

impl ConnLimiter {
    fn new(max_global: usize, max_per_ip: usize) -> Self {
        Self {
            global: AtomicUsize::new(0),
            per_ip: Mutex::new(HashMap::new()),
            max_global,
            max_per_ip,
        }
    }

    fn try_acquire(&self, ip: IpAddr) -> bool {
        let mut map = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        let current_ip = *map.get(&ip).unwrap_or(&0);
        if current_ip >= self.max_per_ip {
            return false;
        }
        let global = self.global.load(Ordering::SeqCst);
        if global >= self.max_global {
            return false;
        }
        self.global.fetch_add(1, Ordering::SeqCst);
        map.insert(ip, current_ip + 1);
        true
    }

    fn release(&self, ip: IpAddr) {
        self.global.fetch_sub(1, Ordering::SeqCst);
        let mut map = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = map.get_mut(&ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&ip);
            }
        }
    }
}

struct ConnGuard {
    limiter: Arc<ConnLimiter>,
    ip: IpAddr,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.limiter.release(self.ip);
    }
}

/// Bind and accept Stratum connections. When `tls` is set, each socket is wrapped in TLS.
///
/// Uses the GPU / high-hashrate start difficulty. Prefer [`listen_stratum_on`] when
/// serving the CPU / agent port.
pub fn listen_stratum(
    pool: Arc<Pool>,
    bind: &str,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), String> {
    let port = StratumPort::gpu(&pool.cfg);
    listen_stratum_on(pool, bind, tls, port)
}

/// Bind and accept Stratum connections with explicit per-port difficulty.
///
/// Connection caps are shared across every listener on the same [`Pool`].
pub fn listen_stratum_on(
    pool: Arc<Pool>,
    bind: &str,
    tls: Option<Arc<rustls::ServerConfig>>,
    port: StratumPort,
) -> Result<(), String> {
    let listener = TcpListener::bind(bind).map_err(|e| e.to_string())?;
    serve_stratum_listener(pool, listener, tls, port)
}

/// Accept Stratum connections on an already-bound listener.
pub fn serve_stratum_listener(
    pool: Arc<Pool>,
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    port: StratumPort,
) -> Result<(), String> {
    let limiter = pool.limiter.clone();
    for conn in listener.incoming() {
        let stream = conn.map_err(|e| e.to_string())?;
        let ip = stream
            .peer_addr()
            .map(|a| a.ip())
            .unwrap_or(IpAddr::from([0, 0, 0, 0]));
        if !limiter.try_acquire(ip) {
            drop(stream);
            continue;
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let p = pool.clone();
        let tls = tls.clone();
        let guard = ConnGuard {
            limiter: limiter.clone(),
            ip,
        };
        std::thread::spawn(move || {
            let _guard = guard;
            if let Some(cfg) = tls {
                match rustls::ServerConnection::new(cfg) {
                    Ok(conn) => {
                        let tls_stream = rustls::StreamOwned::new(conn, stream);
                        if let Err(e) = serve_stratum_io_on(p, tls_stream, port) {
                            eprintln!("stratum: {e}");
                        }
                    }
                    Err(e) => eprintln!("tls accept: {e}"),
                }
            } else if let Err(e) = serve_stratum_conn_on(p, stream, port) {
                eprintln!("stratum: {e}");
            }
        });
    }
    Ok(())
}

fn parse_genesis(s: &str) -> Result<Hash32, String> {
    let b = hex::decode(s).map_err(|_| "bad genesis hex")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| "genesis must be 32 bytes")?;
    Ok(Hash32(arr))
}

fn fees_from(est: &Value) -> Result<(u128, u128), String> {
    let max_fee = est
        .get("max_fee_per_gas")
        .and_then(Value::as_str)
        .ok_or("estimateFee.max_fee_per_gas")?
        .parse()
        .map_err(|_| "bad max_fee_per_gas")?;
    let tip = est
        .get("tip_normal")
        .and_then(Value::as_str)
        .ok_or("estimateFee.tip_normal")?
        .parse()
        .map_err(|_| "bad tip_normal")?;
    Ok((max_fee, tip))
}

/// Gas limit signed into every payout transaction.
///
/// The node refuses bbc_simulate for any transaction whose gas_limit is above
/// rpc_simulate_gas_cap (default 5,000,000, GasAboveSimulateCap), and the pool
/// simulates each payout before signing it, so this must stay at or below that cap.
/// Measured on the real bbc-vm: a distribute call costs about 66k gas for one
/// recipient plus about 10k per extra recipient, so 5,000,000 covers roughly 440
/// recipients per batch. Larger batches would run out of gas and be refunded.
pub const PAYOUT_GAS_LIMIT: u64 = 5_000_000;

struct BuiltPayout {
    hex_tx: String,
    txid: String,
    nonce: u64,
    valid_until: u64,
}

/// Confirmations window used for both the persisted batch and the signed transaction.
pub fn payout_valid_until(height: u64) -> u64 {
    height.saturating_add(120)
}

/// How a payout receipt should be treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptDecision {
    /// Included and succeeded.
    Confirm,
    /// Included and failed (`failed`, `reverted`, `out_of_gas`, …).
    Refund,
    /// Missing, empty, or still pending.
    Wait,
}

/// Classify a `bbc_getReceipt` status. Any non-success terminal status refunds.
pub fn classify_receipt(status: Option<&str>) -> ReceiptDecision {
    match status {
        Some("success") => ReceiptDecision::Confirm,
        Some("") | Some("pending") | None => ReceiptDecision::Wait,
        Some(_) => ReceiptDecision::Refund,
    }
}

/// Rebroadcast only for live payouts when the node does not already know the tx.
pub fn may_rebroadcast(live: bool, tx_known: bool) -> bool {
    live && !tx_known
}

fn build_payout_tx(
    pool: &Pool,
    kp: &bbc_crypto::sig::signing::MlDsa65Keypair,
    contract: bbc_crypto::Address,
    batch_id: u64,
    list: &[Payout],
    nonce_override: Option<u64>,
    valid_until: u64,
) -> Result<BuiltPayout, String> {
    let info = pool.rpc.chain_info().map_err(|e| e.to_string())?;
    let chain_id = info
        .get("chain_id")
        .and_then(Value::as_u64)
        .ok_or("chainInfo.chain_id")?;
    if chain_id != u64::from(MAINNET_CHAIN_ID) {
        return Err("node is not beta mainnet".into());
    }
    let genesis_s = info
        .get("genesis_id")
        .and_then(Value::as_str)
        .ok_or("chainInfo.genesis_id")?;
    if genesis_s != MAINNET_GENESIS_ID {
        return Err("genesis mismatch".into());
    }
    let genesis = parse_genesis(genesis_s)?;
    let sender = sign::address(kp);
    let acct = pool
        .rpc
        .get_account(&encode_mainnet(&sender))
        .map_err(|e| e.to_string())?;
    let nonce = match nonce_override {
        Some(n) => n,
        None => acct
            .get("next_nonce")
            .and_then(Value::as_u64)
            .ok_or("account.next_nonce")?,
    };
    let include_pk = acct.get("key_scheme").map(Value::is_null).unwrap_or(true);
    let gas_limit = PAYOUT_GAS_LIMIT;
    let est = pool
        .rpc
        .estimate_fee(Some(gas_limit), None)
        .map_err(|e| e.to_string())?;
    let (max_fee, tip) = fees_from(&est)?;
    let args = encode_distribute(batch_id, list).map_err(|e| e.to_string())?;
    let value = total_amount(list).map_err(|e| e.to_string())?;
    let body = TxBody {
        chain_id: MAINNET_CHAIN_ID,
        sender,
        nonce,
        valid_until,
        gas_limit,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: tip,
        action: Action::CallContract {
            contract,
            value: Amount(value),
            entry: b"distribute".to_vec(),
            args,
        },
        max_storage_deposit: 0,
    };
    let txid = body.txid().to_hex();
    let signed = sign::sign(kp, body, &genesis, include_pk).map_err(|e| e.to_string())?;
    let hex_tx = hex::encode(signed.to_canonical_bytes());
    let sim = pool.rpc.simulate(&hex_tx).map_err(|e| e.to_string())?;
    require_simulate_success(&sim).map_err(|e| e.to_string())?;
    eprintln!(
        "payout simulate batch {batch_id}: gas_used={} storage_deposit_needed={}",
        sim.get("gas_used").and_then(Value::as_u64).unwrap_or(0),
        sim.get("storage_deposit_needed")
            .and_then(Value::as_str)
            .unwrap_or("?")
    );
    Ok(BuiltPayout {
        hex_tx,
        txid,
        nonce,
        valid_until,
    })
}

fn is_not_found(err: &bbc_pool_protocol::rpc::RpcError) -> bool {
    match err {
        bbc_pool_protocol::rpc::RpcError::Method { message, .. } => {
            message.eq_ignore_ascii_case("not found") || message.contains("not found")
        }
        _ => false,
    }
}

fn receipt_status(pool: &Pool, txid: &str) -> Result<Option<String>, String> {
    match pool.rpc.get_receipt(txid) {
        Ok(r) => Ok(r.get("status").and_then(Value::as_str).map(str::to_string)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn tx_known(pool: &Pool, txid: &str) -> Result<bool, String> {
    match pool.rpc.get_transaction(txid) {
        Ok(_) => Ok(true),
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

fn best_height(pool: &Pool) -> Result<u64, String> {
    let info = pool.rpc.chain_info().map_err(|e| e.to_string())?;
    info.get("best_height")
        .and_then(Value::as_u64)
        .ok_or_else(|| "chainInfo.best_height".into())
}

fn sender_next_nonce(
    pool: &Pool,
    kp: &bbc_crypto::sig::signing::MlDsa65Keypair,
) -> Result<u64, String> {
    let sender = sign::address(kp);
    let acct = pool
        .rpc
        .get_account(&encode_mainnet(&sender))
        .map_err(|e| e.to_string())?;
    acct.get("next_nonce")
        .and_then(Value::as_u64)
        .ok_or_else(|| "account.next_nonce".into())
}

/// Reconcile an unresolved payout batch against receipts, the mempool, and the sender nonce.
fn reconcile_batch(
    pool: &Pool,
    kp: Option<&bbc_crypto::sig::signing::MlDsa65Keypair>,
    batch: &PayoutBatch,
    live: bool,
) -> Result<bool, String> {
    if let Some(txid) = batch.txid.as_deref() {
        match classify_receipt(receipt_status(pool, txid)?.as_deref()) {
            ReceiptDecision::Confirm => {
                pool.store.confirm_batch(batch.batch_id)?;
                eprintln!("payout batch {} confirmed txid={txid}", batch.batch_id);
                return Ok(true);
            }
            ReceiptDecision::Refund => {
                pool.store.refund_batch(batch.batch_id)?;
                eprintln!(
                    "payout batch {} failed on-chain; balances refunded",
                    batch.batch_id
                );
                return Ok(true);
            }
            ReceiptDecision::Wait => {}
        }
        let height = best_height(pool)?;
        let known = tx_known(pool, txid)?;
        if !known && height > batch.valid_until {
            pool.store.refund_batch(batch.batch_id)?;
            eprintln!(
                "payout batch {} expired at height {height} (valid_until {}); refunded",
                batch.batch_id, batch.valid_until
            );
            return Ok(true);
        }
        if may_rebroadcast(live, known)
            && let Some(hex_tx) = batch.signed_tx.as_deref()
        {
            match pool.rpc.send_raw(hex_tx) {
                Ok(_) => {
                    pool.store.mark_batch_pending(batch.batch_id)?;
                    eprintln!("payout batch {} rebroadcast txid={txid}", batch.batch_id);
                }
                Err(e) => eprintln!("payout rebroadcast batch {}: {e}", batch.batch_id),
            }
        }
        let _ = kp;
        return Ok(false);
    }
    // Prepared but never signed: nothing was broadcast.
    pool.store.refund_batch(batch.batch_id)?;
    eprintln!(
        "payout batch {} had no signed tx; refunded reserved balances",
        batch.batch_id
    );
    Ok(true)
}

fn items_from_group(group: &[Payout]) -> Vec<(String, u128)> {
    group
        .iter()
        .map(|p| (encode_mainnet(&p.to), p.amount))
        .collect()
}

fn payouts_from_batch(batch: &PayoutBatch) -> Result<Vec<Payout>, String> {
    let mut out = Vec::new();
    for (addr, amount) in &batch.items {
        out.push(Payout {
            to: decode_mainnet(addr).map_err(|e| e.to_string())?,
            amount: *amount,
        });
    }
    Ok(out)
}

/// Dry-run or live payout pass. Live mode broadcasts only when `dry_run_payouts` is false.
pub fn run_payouts(pool: &Pool) -> Result<usize, String> {
    let live = !pool.cfg.dry_run_payouts;
    if live && (pool.cfg.payout_contract.is_none() || !pool.cfg.has_payout_key()) {
        return Err("live payouts need payout_contract and a payout key".into());
    }
    let contract = pool
        .cfg
        .payout_contract
        .as_deref()
        .map(decode_mainnet)
        .transpose()
        .map_err(|e| e.to_string())?;
    let kp = keys::load_payout_key(&pool.cfg)?;

    if let Some(pending) = pool.store.pending_batch()? {
        if pending.status == "prepared" && pending.signed_tx.is_none() {
            if let (Some(contract), Some(kp)) = (contract, kp.as_ref()) {
                let list = payouts_from_batch(&pending)?;
                let built = build_payout_tx(
                    pool,
                    kp,
                    contract,
                    pending.batch_id,
                    &list,
                    Some(pending.sender_nonce),
                    pending.valid_until,
                )?;
                if built.valid_until != pending.valid_until {
                    pool.store.refund_batch(pending.batch_id)?;
                    return Err("payout valid_until mismatch".into());
                }
                pool.store
                    .attach_signed_tx(pending.batch_id, &built.txid, &built.hex_tx)?;
                if live {
                    match pool.rpc.send_raw(&built.hex_tx) {
                        Ok(_) => pool.store.mark_batch_pending(pending.batch_id)?,
                        Err(e) => eprintln!("payout broadcast batch {}: {e}", pending.batch_id),
                    }
                }
            } else {
                pool.store.refund_batch(pending.batch_id)?;
            }
        }
        if let Some(still) = pool.store.pending_batch()? {
            let resolved = reconcile_batch(pool, kp.as_ref(), &still, live)?;
            if !resolved {
                return Ok(0);
            }
        }
    }

    let threshold: u128 = pool
        .cfg
        .payout_threshold
        .parse()
        .map_err(|_| "bad payout_threshold")?;
    let rows = pool.store.payable_above(threshold)?;
    let (groups, quarantined) = payout::batches(&rows, pool.cfg.payout_contract.as_deref())?;
    for q in quarantined {
        eprintln!("quarantine payout recipient {}: {}", q.address, q.reason);
        pool.store.quarantine(&q.address, &q.reason)?;
    }
    if groups.is_empty() {
        return Ok(0);
    }
    let mut n = 0usize;
    for g in &groups {
        if !live {
            let batch_id = pool.store.peek_batch_id()?;
            eprintln!(
                "payout dry-run batch {batch_id}: {} recipients, total {}",
                g.len(),
                total_amount(g).unwrap_or(0)
            );
            if let (Some(contract), Some(kp)) = (contract, kp.as_ref()) {
                let info = pool.rpc.chain_info().map_err(|e| e.to_string())?;
                let height = info
                    .get("best_height")
                    .and_then(Value::as_u64)
                    .ok_or("chainInfo.best_height")?;
                let _ = build_payout_tx(
                    pool,
                    kp,
                    contract,
                    batch_id,
                    g,
                    None,
                    payout_valid_until(height),
                )?;
            }
            n += 1;
            continue;
        }
        let Some(kp) = kp.as_ref() else {
            return Err("live payouts need payout_contract and a payout key".into());
        };
        let Some(contract) = contract else {
            return Err("live payouts need payout_contract and a payout key".into());
        };
        let info = pool.rpc.chain_info().map_err(|e| e.to_string())?;
        let height = info
            .get("best_height")
            .and_then(Value::as_u64)
            .ok_or("chainInfo.best_height")?;
        let nonce = sender_next_nonce(pool, kp)?;
        let items = items_from_group(g);
        let valid_until = payout_valid_until(height);
        let batch_id = pool
            .store
            .begin_payout_batch(nonce, valid_until, &items, Pool::now())?;
        let built = match build_payout_tx(pool, kp, contract, batch_id, g, Some(nonce), valid_until)
        {
            Ok(b) => b,
            Err(e) => {
                pool.store.refund_batch(batch_id)?;
                return Err(e);
            }
        };
        if built.valid_until != valid_until {
            pool.store.refund_batch(batch_id)?;
            return Err("payout valid_until mismatch".into());
        }
        pool.store
            .attach_signed_tx(batch_id, &built.txid, &built.hex_tx)?;
        match pool.rpc.send_raw(&built.hex_tx) {
            Ok(_) => {
                pool.store.mark_batch_pending(batch_id)?;
                eprintln!(
                    "payout broadcast batch {batch_id} txid={} nonce={}",
                    built.txid, built.nonce
                );
            }
            Err(e) => {
                eprintln!("payout broadcast batch {batch_id}: {e}");
            }
        }
        if let Ok(Some(status)) = receipt_status(pool, &built.txid)
            && status == "success"
        {
            pool.store.confirm_batch(batch_id)?;
        }
        n += 1;
        // One unresolved live batch at a time.
        if pool.store.pending_batch()?.is_some() {
            break;
        }
    }
    Ok(n)
}

/// Best-effort chain tip: height and block id.
pub fn poll_tip(rpc: &RpcClient) -> Result<(u64, String), String> {
    let info = rpc.chain_info().map_err(|e| e.to_string())?;
    let height = info
        .get("best_height")
        .and_then(Value::as_u64)
        .ok_or_else(|| "chainInfo.best_height".to_string())?;
    let id = info
        .get("best_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "chainInfo.best_id".to_string())?
        .to_string();
    Ok((height, id))
}

/// Read SSE until a head height is parsed, with a short timeout handled by the caller.
pub fn read_sse_tip(events_url: &str) -> Result<(u64, Option<String>), String> {
    let ep = bbc_pool_protocol::rpc::parse_loopback_url(events_url).map_err(|e| e.to_string())?;
    let addr = *ep.addrs.first().ok_or("no sse addr")?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(35)))
        .map_err(|e| e.to_string())?;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
        ep.path, ep.host
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let (head, mut leftover) =
        bbc_pool_protocol::http::read_head(&mut stream, 1024 * 1024).map_err(|e| e.to_string())?;
    if head.status != 200 {
        return Err(format!("sse http {}", head.status));
    }
    let mut decoded = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        if head.chunked {
            let _ = bbc_pool_protocol::http::take_chunked_bytes(
                &mut leftover,
                &mut decoded,
                1024 * 1024,
            )?;
        } else if !leftover.is_empty() {
            decoded.append(&mut leftover);
        }
        let text = String::from_utf8_lossy(&decoded);
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
                && v.get("type").and_then(Value::as_str).unwrap_or("head") == "head"
                && let Some(h) = v.get("height").and_then(Value::as_u64)
            {
                let id = v
                    .get("id")
                    .or_else(|| v.get("hash"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return Ok((h, id));
            }
        }
        let n = stream.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("sse closed".into());
        }
        leftover.extend_from_slice(&tmp[..n]);
        if leftover.len() > 1024 * 1024 || decoded.len() > 1024 * 1024 {
            return Err("sse buffer".into());
        }
    }
}

/// Back-compat alias used by older call sites.
pub fn read_sse_height(events_url: &str) -> Result<u64, String> {
    read_sse_tip(events_url).map(|(h, _)| h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_crypto::Address;
    use bbc_pool_protocol::difficulty::share_target;
    use std::io::{Read, Write};

    #[test]
    fn payout_gas_limit_within_node_simulate_cap() {
        // Default node rpc_simulate_gas_cap.
        const { assert!(PAYOUT_GAS_LIMIT <= 5_000_000) };
        // Headroom for the batches seen so far (a handful of recipients, < 300k gas).
        const { assert!(PAYOUT_GAS_LIMIT >= 1_000_000) };
    }

    #[test]
    fn authorize_rejects_zero_and_contract() {
        let zero = encode_mainnet(&Address([0u8; 32]));
        let contract = encode_mainnet(&Address([0x99; 32]));
        let honest = encode_mainnet(&Address([0x42; 32]));
        assert!(authorize_miner(&zero, Some(&contract)).is_err());
        assert!(authorize_miner(&contract, Some(&contract)).is_err());
        assert_eq!(authorize_miner(&honest, Some(&contract)).unwrap(), honest);
    }

    #[test]
    fn authorize_user_strips_optional_namespace() {
        let honest = encode_mainnet(&Address([0x42; 32]));
        let plain = format!("{honest}.rig1");
        assert_eq!(authorize_user(&plain, ""), honest);
        assert_eq!(authorize_user(&plain, "pool2"), honest);
        let namespaced = format!("pool2.{honest}.rig1");
        assert_eq!(authorize_user(&namespaced, "pool2"), honest);
        assert_eq!(authorize_user(&namespaced, ""), "pool2");
    }

    #[test]
    fn credits_after_fee_keep_the_sum_invariant() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let miner_a = encode_mainnet(&Address([0x43; 32]));
        let miner_b = encode_mainnet(&Address([0x44; 32]));
        let shares = vec![(miner_a.clone(), 3u64), (miner_b.clone(), 1)];
        let reward = 1_000_000u128;

        let zero = credits_after_fee(reward, 0, &payout, &payout, &shares);
        let zero_sum: u128 = zero.iter().map(|c| c.1).sum();
        assert_eq!(zero_sum, reward);

        let (fee, miner_reward) = fee::split_reward(reward, 10);
        assert_eq!(fee, 1_000);
        let kept = credits_after_fee(reward, 10, &payout, &payout, &shares);
        let kept_sum: u128 = kept.iter().map(|c| c.1).sum();
        assert_eq!(kept_sum, miner_reward);
        assert_eq!(kept_sum.saturating_add(fee), reward);
        assert!(kept.iter().all(|(a, _)| a != &payout));

        let other = encode_mainnet(&Address([0x55; 32]));
        let paid = credits_after_fee(reward, 10, &other, &payout, &shares);
        let paid_sum: u128 = paid.iter().map(|c| c.1).sum();
        assert_eq!(paid_sum, reward);
        assert_eq!(
            paid.iter().find(|(a, _)| a == &other).map(|c| c.1),
            Some(fee)
        );
    }

    #[test]
    fn authorize_canonicalizes() {
        let honest = encode_mainnet(&Address([0x42; 32]));
        let (decoded, canonical) = canonical_mainnet(&honest).unwrap();
        assert_eq!(canonical, honest);
        assert_eq!(
            authorize_miner(&honest, None).unwrap(),
            encode_mainnet(&decoded)
        );
    }

    #[test]
    fn mix_must_be_32_bytes() {
        assert!(parse_mix("00").is_err());
        assert!(parse_mix(&"11".repeat(32)).is_ok());
        assert!(parse_mix("zz").is_err());
    }

    fn blank_session(difficulty: u64) -> StratumSession {
        StratumSession {
            authorized: None,
            start_difficulty: difficulty,
            resume_cap: None,
            difficulty,
            sent_difficulty: Some(difficulty),
            grace_difficulty: None,
            grace_until: None,
            range: partition(0),
            last_job: 0,
            share_times: VecDeque::new(),
            submit_times: VecDeque::new(),
            malformed: 0,
            invalid_shares: 0,
            authorized_once: false,
            connected_at: 1_700_000_000,
            last_adjust_at: 1_700_000_000,
            window_start: 1_700_000_000,
        }
    }

    #[test]
    fn vardiff_burst_keeps_announced_difficulty_and_does_not_kick() {
        let mut session = blank_session(1);
        let now = 1_700_000_000u64;
        // Meets difficulty 1 and misses difficulty 2. This is an in-flight share hashed
        // before the miner has seen any `mining.set_difficulty`.
        let value = share_target(2)
            .0
            .saturating_add(bbc_types::U256::from(1u64));
        assert!(hash_meets_target(value, share_target(1).0));
        assert!(!hash_meets_target(value, share_target(2).0));
        for i in 0..89 {
            session.share_times.push_back(now);
            let prev = grace_floor(&session, now);
            let credited = credited_difficulty(value, session.difficulty, prev);
            assert!(
                credited.is_some(),
                "share {i} rejected at difficulty {} grace {prev:?}",
                session.difficulty
            );
            let observed = window_count(&session.share_times, session.window_start, now);
            let next = vardiff::next_difficulty(vardiff::VardiffSample {
                current: session.difficulty,
                shares_in_window: observed,
                window_elapsed_secs: now.saturating_sub(session.window_start),
                since_connect_secs: now.saturating_sub(session.connected_at),
                since_adjust_secs: now.saturating_sub(session.last_adjust_at),
                target_shares_per_min: 12,
                min_difficulty: 1,
                max_difficulty: vardiff::DEFAULT_MAX_DIFFICULTY,
            });
            apply_vardiff(&mut session, next, now);
        }
        assert!(session.difficulty > 1, "vardiff did not rise");
        assert_eq!(grace_floor(&session, now), Some(1));
        assert_eq!(session.invalid_shares, 0);
        let later = now + VARDIFF_GRACE_SECS;
        assert!(grace_floor(&session, later).is_none());
        assert!(credited_difficulty(value, session.difficulty, None).is_none());
    }

    fn retarget_session(session: &mut StratumSession, now: u64) {
        let observed = window_count(&session.share_times, session.window_start, now).max(
            window_count(&session.submit_times, session.window_start, now),
        );
        let next = vardiff::next_difficulty(vardiff::VardiffSample {
            current: session.difficulty,
            shares_in_window: observed,
            window_elapsed_secs: now.saturating_sub(session.window_start),
            since_connect_secs: now.saturating_sub(session.connected_at),
            since_adjust_secs: now.saturating_sub(session.last_adjust_at),
            target_shares_per_min: 12,
            min_difficulty: 1,
            max_difficulty: vardiff::DEFAULT_MAX_DIFFICULTY,
        });
        apply_vardiff(session, next, now);
    }

    #[test]
    fn vardiff_does_not_halve_on_fresh_or_post_step_shares() {
        let mut session = blank_session(65_536);
        let start = session.connected_at;
        for i in 0..5 {
            let now = start + i;
            session.share_times.push_back(now);
            retarget_session(&mut session, now);
            assert_eq!(
                session.difficulty, 65_536,
                "fresh connection halved on share {i}"
            );
        }

        let raised_at = start + 10;
        apply_vardiff(&mut session, 131_072, raised_at);
        session.share_times.push_back(raised_at + 1);
        retarget_session(&mut session, raised_at + 1);
        assert_eq!(
            session.difficulty, 131_072,
            "difficulty halved immediately after a step-up"
        );

        // After a full quiet window the pool may lower once, then must wait again.
        let later = raised_at + vardiff::VARDIFF_WINDOW_SECS;
        session.share_times.push_back(later);
        retarget_session(&mut session, later);
        assert_eq!(session.difficulty, 65_536);
        session.share_times.push_back(later + 1);
        retarget_session(&mut session, later + 1);
        assert_eq!(
            session.difficulty, 65_536,
            "difficulty halved again on the next share"
        );
    }

    #[test]
    fn vardiff_steady_stream_stays_flat_and_fast_rig_ramps_up() {
        let mut steady = blank_session(65_536);
        let start = steady.connected_at;
        for i in 1..=48 {
            let now = start + i * 5;
            while steady
                .share_times
                .front()
                .is_some_and(|t| now.saturating_sub(*t) > 60)
            {
                steady.share_times.pop_front();
            }
            steady.share_times.push_back(now);
            retarget_session(&mut steady, now);
        }
        assert_eq!(
            steady.difficulty, 65_536,
            "steady 12 shares/min whipsawed to {}",
            steady.difficulty
        );

        let mut fast = blank_session(4);
        let t0 = fast.connected_at;
        for _ in 0..40 {
            let now = t0 + 1;
            fast.share_times.push_back(now);
            retarget_session(&mut fast, now);
        }
        assert!(
            fast.difficulty > 4,
            "high share rate did not ramp difficulty, stayed at {}",
            fast.difficulty
        );
    }

    #[test]
    fn stale_jobs_do_not_count_toward_invalid_disconnect() {
        let mut session = blank_session(4);
        for _ in 0..MAX_INVALID_SHARES.saturating_add(8) {
            assert!(note_rejected_share(&mut session, "stale job").is_ok());
        }
        assert_eq!(session.invalid_shares, 0);
        for _ in 0..MAX_INVALID_SHARES.saturating_add(8) {
            assert!(note_rejected_share(&mut session, "low difficulty share").is_ok());
        }
        assert_eq!(session.invalid_shares, 0);
        for i in 0..MAX_INVALID_SHARES {
            let err = note_rejected_share(&mut session, "bad mix");
            if i + 1 == MAX_INVALID_SHARES {
                assert_eq!(err, Err("too many invalid shares".into()));
            } else {
                assert!(err.is_ok(), "{err:?}");
            }
        }
    }

    #[test]
    fn grace_accepts_previous_difficulty() {
        // A hash that meets difficulty 1 but not difficulty 4.
        let easy = share_target(1).0;
        let hard = share_target(4).0;
        let value = hard.saturating_add(bbc_types::U256::from(1u64));
        assert!(value <= easy);
        assert!(credited_difficulty(value, 4, None).is_none());
        assert_eq!(credited_difficulty(value, 4, Some(1)), Some(1));
        assert_eq!(credited_difficulty(hard, 4, Some(1)), Some(4));
    }

    #[test]
    fn connection_limiter_caps_global_and_ip() {
        let lim = ConnLimiter::new(2, 1);
        let a = IpAddr::from([127, 0, 0, 1]);
        let b = IpAddr::from([127, 0, 0, 2]);
        assert!(lim.try_acquire(a));
        assert!(!lim.try_acquire(a));
        assert!(lim.try_acquire(b));
        assert!(!lim.try_acquire(IpAddr::from([127, 0, 0, 3])));
        lim.release(a);
        assert!(lim.try_acquire(a));
    }

    #[test]
    fn canonical_block_requires_matching_id_and_coinbase() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let id = "aa".repeat(32);
        let ok = json!({
            "id": id,
            "coinbase": { "outputs": [{ "address": payout, "amount": "1" }] }
        });
        assert!(canonical_match(&ok, &id, &payout));
        let bad_id = json!({
            "id": "bb".repeat(32),
            "coinbase": { "outputs": [{ "address": payout, "amount": "1" }] }
        });
        assert!(!canonical_match(&bad_id, &id, &payout));
        let other = encode_mainnet(&Address([0x43; 32]));
        let bad_cb = json!({
            "id": id,
            "coinbase": { "outputs": [{ "address": other, "amount": "1" }] }
        });
        assert!(!canonical_match(&bad_cb, &id, &payout));
    }

    #[test]
    fn receipt_failures_are_terminal() {
        assert_eq!(classify_receipt(Some("success")), ReceiptDecision::Confirm);
        assert_eq!(classify_receipt(Some("pending")), ReceiptDecision::Wait);
        assert_eq!(classify_receipt(None), ReceiptDecision::Wait);
        for status in [
            "failed",
            "reverted",
            "out_of_gas",
            "storage_deposit_limit",
            "vault_failed",
        ] {
            assert_eq!(
                classify_receipt(Some(status)),
                ReceiptDecision::Refund,
                "{status}"
            );
        }
    }

    #[test]
    fn dry_run_does_not_rebroadcast() {
        assert!(may_rebroadcast(true, false));
        assert!(!may_rebroadcast(true, true));
        assert!(!may_rebroadcast(false, false));
        assert!(!may_rebroadcast(false, true));
    }

    #[test]
    fn payout_valid_until_is_height_plus_120() {
        assert_eq!(payout_valid_until(10), 130);
        assert_eq!(payout_valid_until(0), 120);
    }

    fn tmp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bbc-pool-lib-{name}-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&dir);
        dir
    }

    fn pool_cfg(db: std::path::PathBuf, payout: &str) -> Config {
        Config {
            rpc_url: "http://127.0.0.1:8645/rpc".into(),
            events_url: "http://127.0.0.1:8645/v1/events".into(),
            payout_address: payout.into(),
            stratum_bind: "127.0.0.1:0".into(),
            cpu_stratum_bind: String::new(),
            public_host: "pool.blazarforce.net".into(),
            stats_bind: "127.0.0.1:0".into(),
            db_path: db,
            state_dir: None,
            pool_name: "BBC Pool".into(),
            pool_tagline: "Blazar Bot Chain".into(),
            worker_namespace: String::new(),
            public_url: String::new(),
            explorer_url: "https://explorer.blazarforce.net".into(),
            pool_fee_bps: 0,
            fee_address: None,
            payout_keystore: None,
            payout_password_file: None,
            tls_cert: None,
            tls_key: None,
            payout_threshold: "1000000000000000".into(),
            dry_run_payouts: true,
            start_difficulty: 65_536,
            cpu_start_difficulty: 1_024,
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

    fn read_json_line(stream: &mut std::net::TcpStream) -> serde_json::Value {
        read_json_line_buf(stream, &mut Vec::new())
    }

    fn read_json_line_buf(
        stream: &mut std::net::TcpStream,
        leftover: &mut Vec<u8>,
    ) -> serde_json::Value {
        let mut tmp = [0u8; 512];
        loop {
            if let Some(i) = leftover.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&leftover[..=i]).trim().to_string();
                leftover.drain(..=i);
                return serde_json::from_str(&line).unwrap();
            }
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "stratum closed");
            leftover.extend_from_slice(&tmp[..n]);
        }
    }

    #[test]
    fn returning_worker_resumes_stored_difficulty() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let miner = encode_mainnet(&Address([0x43; 32]));
        let db = tmp_db("resume");
        {
            let store = Store::open(&db).unwrap();
            store
                .insert_share(&miner, "tmpl", 1, 40_000_000, 10, 1_700_000_000)
                .unwrap();
        }
        let pool = Arc::new(Pool::new(pool_cfg(db.clone(), &payout)).unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pool_srv = pool.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = serve_stratum_conn(pool_srv, stream);
        });
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(b"{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[]}\n")
            .unwrap();
        let _ = read_json_line(&mut client);
        let auth = format!(
            "{{\"id\":2,\"method\":\"mining.authorize\",\"params\":[\"{miner}.rig1\",\"x\"]}}\n"
        );
        client.write_all(auth.as_bytes()).unwrap();
        let mut saw_diff = None;
        for _ in 0..4 {
            let v = read_json_line(&mut client);
            if v.get("method").and_then(Value::as_str) == Some("mining.set_difficulty") {
                saw_diff = v
                    .get("params")
                    .and_then(Value::as_array)
                    .and_then(|p| p.first())
                    .and_then(Value::as_u64);
                break;
            }
        }
        assert_eq!(saw_diff, Some(40_000_000));
        drop(client);
        let _ = server.join();
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn new_worker_starts_at_configured_difficulty() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let miner = encode_mainnet(&Address([0x44; 32]));
        let db = tmp_db("start-diff");
        let pool = Arc::new(Pool::new(pool_cfg(db.clone(), &payout)).unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pool_srv = pool.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = serve_stratum_conn(pool_srv, stream);
        });
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(b"{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[]}\n")
            .unwrap();
        let _ = read_json_line(&mut client);
        let auth = format!(
            "{{\"id\":2,\"method\":\"mining.authorize\",\"params\":[\"{miner}.rig1\",\"x\"]}}\n"
        );
        client.write_all(auth.as_bytes()).unwrap();
        let mut saw_diff = None;
        for _ in 0..4 {
            let v = read_json_line(&mut client);
            if v.get("method").and_then(Value::as_str) == Some("mining.set_difficulty") {
                saw_diff = v
                    .get("params")
                    .and_then(Value::as_array)
                    .and_then(|p| p.first())
                    .and_then(Value::as_u64);
                break;
            }
        }
        assert_eq!(saw_diff, Some(65_536));
        drop(client);
        let _ = server.join();
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn submit_rate_soft_rejects_before_disconnect() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let miner = encode_mainnet(&Address([0x45; 32]));
        let db = tmp_db("rate");
        let pool = Pool::new(pool_cfg(db.clone(), &payout)).unwrap();
        let mut session = blank_session(65_536);
        session.authorized = Some(miner.clone());
        session.authorized_once = true;
        let now = Pool::now();
        for _ in 0..MAX_SUBMITS_PER_MIN {
            session.submit_times.push_back(now);
        }
        let req = StratumRequest {
            id: Some(json!(3)),
            method: "mining.submit".into(),
            params: vec![
                json!(format!("{miner}.rig1")),
                json!("1"),
                json!("1"),
                json!("00"),
            ],
        };
        let soft = handle_stratum(&pool, &req, &mut session).unwrap();
        let soft = soft.expect("soft reject response");
        assert_eq!(soft.result, Some(json!(false)));
        let err = soft.error.expect("soft reject error");
        assert_eq!(err[1], json!("submit rate limit"));
        while session.submit_times.len() < HARD_SUBMITS_PER_MIN {
            session.submit_times.push_back(now);
        }
        let hard = handle_stratum(&pool, &req, &mut session);
        assert_eq!(hard.err().as_deref(), Some("submit rate limit"));
        assert_eq!(HASHRATE_WINDOW_SECS, 300);
        let _ = std::fs::remove_file(&db);
    }

    fn spawn_port(pool: Arc<Pool>, port: StratumPort) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let _ = serve_stratum_listener(pool, listener, None, port);
        });
        addr
    }

    fn connect_stratum(addr: std::net::SocketAddr) -> std::net::TcpStream {
        let client = std::net::TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
    }

    struct Handshake {
        difficulty: u64,
        job_id: String,
        nonce_start: u64,
    }

    fn handshake(client: &mut std::net::TcpStream, miner: &str) -> (Handshake, Vec<u8>) {
        let mut leftover = Vec::new();
        client
            .write_all(b"{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[]}\n")
            .unwrap();
        let _ = read_json_line_buf(client, &mut leftover);
        let auth = format!(
            "{{\"id\":2,\"method\":\"mining.authorize\",\"params\":[\"{miner}.rig1\",\"x\"]}}\n"
        );
        client.write_all(auth.as_bytes()).unwrap();
        let mut difficulty = None;
        let mut job = None;
        for _ in 0..8 {
            let v = read_json_line_buf(client, &mut leftover);
            if v.get("method").and_then(Value::as_str) == Some("mining.set_difficulty") {
                difficulty = v
                    .get("params")
                    .and_then(Value::as_array)
                    .and_then(|p| p.first())
                    .and_then(Value::as_u64);
            }
            if v.get("method").and_then(Value::as_str) == Some("mining.notify") {
                let params = v.get("params").and_then(Value::as_array).cloned().unwrap();
                let notify = bbc_pool_protocol::stratum::JobNotify::from_params(&params).unwrap();
                job = Some(notify);
            }
            if difficulty.is_some() && job.is_some() {
                break;
            }
        }
        let job = job.expect("mining.notify");
        let _ = (job.pow_preimage, job.height);
        (
            Handshake {
                difficulty: difficulty.expect("mining.set_difficulty"),
                job_id: job.job_id,
                nonce_start: job.nonce_start,
            },
            leftover,
        )
    }

    fn find_share(
        work: &PoolWork,
        nonce_start: u64,
        meet: u64,
        miss: Option<u64>,
    ) -> (u64, String) {
        let algo = ProgPow094::for_params(&bbc_types::params::ChainParams::mainnet()).unwrap();
        let pre = work.pow_preimage;
        for n in 0..200_000u64 {
            let nonce = nonce_start.saturating_add(n);
            let out = algo.evaluate(&pre, work.height, nonce).unwrap();
            let meets = hash_meets_target(out.value, share_target(meet).0);
            let misses = miss
                .map(|d| !hash_meets_target(out.value, share_target(d).0))
                .unwrap_or(true);
            if meets && misses {
                return (nonce, hex::encode(out.mix_hash.0));
            }
        }
        panic!("no share found for difficulty {meet} miss {miss:?}");
    }

    fn submit_share(
        client: &mut std::net::TcpStream,
        leftover: &mut Vec<u8>,
        miner: &str,
        job_id: &str,
        nonce: u64,
        mix: &str,
    ) -> serde_json::Value {
        let req = format!(
            "{{\"id\":3,\"method\":\"mining.submit\",\"params\":[\"{miner}.rig1\",\"{job_id}\",\"{nonce}\",\"{mix}\"]}}\n"
        );
        client.write_all(req.as_bytes()).unwrap();
        loop {
            let v = read_json_line_buf(client, leftover);
            if v.get("id") == Some(&json!(3)) {
                return v;
            }
        }
    }

    #[test]
    fn multi_port_listeners_use_per_port_start_difficulty() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let gpu_miner = encode_mainnet(&Address([0x51; 32]));
        let cpu_miner = encode_mainnet(&Address([0x52; 32]));
        let db = tmp_db("multi-port");
        let mut cfg = pool_cfg(db.clone(), &payout);
        cfg.stratum_bind = "127.0.0.1:3333".into();
        cfg.cpu_stratum_bind = "127.0.0.1:3334".into();
        cfg.start_difficulty = 65_536;
        cfg.cpu_start_difficulty = 1_024;
        let pool = Arc::new(Pool::new(cfg).unwrap());
        pool.install_test_work(work::test_work(&payout)).unwrap();

        let gpu_addr = spawn_port(pool.clone(), StratumPort::gpu(&pool.cfg));
        let cpu_addr = spawn_port(pool.clone(), StratumPort::cpu(&pool.cfg));

        let mut gpu = connect_stratum(gpu_addr);
        let (gpu_hs, _) = handshake(&mut gpu, &gpu_miner);
        assert_eq!(gpu_hs.difficulty, 65_536);

        let mut cpu = connect_stratum(cpu_addr);
        let (cpu_hs, _) = handshake(&mut cpu, &cpu_miner);
        assert_eq!(cpu_hs.difficulty, 1_024);
        assert_ne!(gpu_hs.nonce_start, cpu_hs.nonce_start);

        drop(gpu);
        drop(cpu);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn cpu_port_accepts_low_difficulty_share_gpu_port_rejects_it() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let cpu_miner = encode_mainnet(&Address([0x53; 32]));
        let gpu_miner = encode_mainnet(&Address([0x54; 32]));
        let db = tmp_db("share-ports");
        let mut cfg = pool_cfg(db.clone(), &payout);
        cfg.stratum_bind = "127.0.0.1:3333".into();
        cfg.cpu_stratum_bind = "127.0.0.1:3334".into();
        cfg.start_difficulty = 64;
        cfg.cpu_start_difficulty = 1;
        cfg.min_difficulty = 1;
        let pool = Arc::new(Pool::new(cfg).unwrap());
        let work = work::test_work(&payout);
        pool.install_test_work(work.clone()).unwrap();

        let gpu_addr = spawn_port(pool.clone(), StratumPort::gpu(&pool.cfg));
        let cpu_addr = spawn_port(pool.clone(), StratumPort::cpu(&pool.cfg));

        let mut cpu = connect_stratum(cpu_addr);
        let (cpu_hs, mut cpu_left) = handshake(&mut cpu, &cpu_miner);
        assert_eq!(cpu_hs.difficulty, 1);
        let (cpu_nonce, cpu_mix) = find_share(&work, cpu_hs.nonce_start, 1, Some(64));
        let accepted = submit_share(
            &mut cpu,
            &mut cpu_left,
            &cpu_miner,
            &cpu_hs.job_id,
            cpu_nonce,
            &cpu_mix,
        );
        assert_eq!(accepted.get("result"), Some(&json!(true)), "{accepted}");

        let mut gpu = connect_stratum(gpu_addr);
        let (gpu_hs, mut gpu_left) = handshake(&mut gpu, &gpu_miner);
        assert_eq!(gpu_hs.difficulty, 64);
        let (low_nonce, low_mix) = find_share(&work, gpu_hs.nonce_start, 1, Some(64));
        let rejected = submit_share(
            &mut gpu,
            &mut gpu_left,
            &gpu_miner,
            &gpu_hs.job_id,
            low_nonce,
            &low_mix,
        );
        assert_eq!(rejected.get("result"), Some(&json!(false)), "{rejected}");
        let err = rejected.get("error").cloned().unwrap_or(json!(null));
        assert_eq!(err[1], json!("low difficulty share"));

        let (gpu_nonce, gpu_mix) = find_share(&work, gpu_hs.nonce_start, 64, None);
        let gpu_ok = submit_share(
            &mut gpu,
            &mut gpu_left,
            &gpu_miner,
            &gpu_hs.job_id,
            gpu_nonce,
            &gpu_mix,
        );
        assert_eq!(gpu_ok.get("result"), Some(&json!(true)), "{gpu_ok}");

        let stats = pool.stats_json().unwrap();
        assert_eq!(stats["shares"], json!(2));
        assert_eq!(stats["workers"], json!(2));

        drop(cpu);
        drop(gpu);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn cpu_port_does_not_resume_stored_gpu_difficulty() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let miner = encode_mainnet(&Address([0x55; 32]));
        let db = tmp_db("cpu-resume");
        {
            let store = Store::open(&db).unwrap();
            store
                .insert_share(&miner, "tmpl", 1, 40_000_000, 10, 1_700_000_000)
                .unwrap();
        }
        let mut cfg = pool_cfg(db.clone(), &payout);
        cfg.cpu_start_difficulty = 1_024;
        let pool = Arc::new(Pool::new(cfg).unwrap());
        pool.install_test_work(work::test_work(&payout)).unwrap();
        let cpu_addr = spawn_port(pool.clone(), StratumPort::cpu(&pool.cfg));
        let mut cpu = connect_stratum(cpu_addr);
        let (hs, _) = handshake(&mut cpu, &miner);
        assert_eq!(hs.difficulty, 1_024);
        drop(cpu);
        let _ = std::fs::remove_file(&db);
    }
}
