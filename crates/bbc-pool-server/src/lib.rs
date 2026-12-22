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
}

impl Pool {
    /// Build a pool from config.
    pub fn new(mut cfg: Config) -> Result<Self, String> {
        cfg.validate()?;
        let rpc = RpcClient::connect(&cfg.rpc_url).map_err(|e| e.to_string())?;
        let store = Store::open(&cfg.db_path)?;
        let algo = ProgPow094::for_params(&bbc_types::params::ChainParams::mainnet())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            cfg,
            rpc,
            store,
            algo,
            work: Mutex::new(None),
            job_seq: Mutex::new(1),
            prefixes: Mutex::new(0),
            seen: Mutex::new(HashSet::new()),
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
                let credits: Vec<(String, u128)> = pplns::split(work.reward, &shares)
                    .into_iter()
                    .map(|c| (c.address, c.amount))
                    .collect();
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
            "pool_fee_percent": 0,
            "payout_threshold": self.cfg.payout_threshold,
            "stratum": "pool.blazarforce.net:3333",
            "maturity_blocks": MATURITY_BLOCKS,
            "status_badge": crate::http::STATUS_BADGE,
        }))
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
            result: Some(json!([[["mining.notify", "bbc-pool"]], "00", 0])),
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
            let addr = user.split('.').next().unwrap_or(user);
            match authorize_miner(addr, pool.cfg.payout_contract.as_deref()) {
                Ok(canonical) => {
                    session.authorized_once = true;
                    let stored = pool.store.worker_difficulty(&canonical).ok().flatten();
                    session.difficulty = vardiff::resume_difficulty(
                        stored,
                        pool.cfg.start_difficulty,
                        pool.cfg.min_difficulty,
                        pool.cfg.max_difficulty,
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

/// Serve one Stratum connection (plain TCP or TLS).
pub fn serve_stratum_io<S: Read + Write>(pool: Arc<Pool>, mut stream: S) -> Result<(), String> {
    let mut buf = Vec::new();
    let prefix = pool.next_prefix();
    let connected_at = Pool::now();
    let mut session = StratumSession {
        authorized: None,
        difficulty: vardiff::clamp_difficulty(
            pool.cfg.start_difficulty,
            pool.cfg.min_difficulty,
            pool.cfg.max_difficulty,
        ),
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

/// Handle one Stratum TCP connection (plain).
pub fn serve_stratum_conn(pool: Arc<Pool>, stream: TcpStream) -> Result<(), String> {
    serve_stratum_io(pool, stream)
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
pub fn listen_stratum(
    pool: Arc<Pool>,
    bind: &str,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), String> {
    let listener = TcpListener::bind(bind).map_err(|e| e.to_string())?;
    let limiter = Arc::new(ConnLimiter::new(
        pool.cfg.max_connections,
        pool.cfg.max_connections_per_ip,
    ));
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
                        if let Err(e) = serve_stratum_io(p, tls_stream) {
                            eprintln!("stratum: {e}");
                        }
                    }
                    Err(e) => eprintln!("tls accept: {e}"),
                }
            } else if let Err(e) = serve_stratum_conn(p, stream) {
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
    let gas_limit = 20_000_000u64;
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
    if live && (pool.cfg.payout_contract.is_none() || pool.cfg.payout_key_file.is_none()) {
        return Err("live payouts need payout_contract and payout_key_file".into());
    }
    let contract = pool
        .cfg
        .payout_contract
        .as_deref()
        .map(decode_mainnet)
        .transpose()
        .map_err(|e| e.to_string())?;
    let kp = pool
        .cfg
        .payout_key_file
        .as_deref()
        .map(keys::load_keypair)
        .transpose()?;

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
            return Err("live payouts need payout_contract and payout_key_file".into());
        };
        let Some(contract) = contract else {
            return Err("live payouts need payout_contract and payout_key_file".into());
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
    fn authorize_rejects_zero_and_contract() {
        let zero = encode_mainnet(&Address([0u8; 32]));
        let contract = encode_mainnet(&Address([0x99; 32]));
        let honest = encode_mainnet(&Address([0x42; 32]));
        assert!(authorize_miner(&zero, Some(&contract)).is_err());
        assert!(authorize_miner(&contract, Some(&contract)).is_err());
        assert_eq!(authorize_miner(&honest, Some(&contract)).unwrap(), honest);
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
            stats_bind: "127.0.0.1:0".into(),
            db_path: db,
            tls_cert: None,
            tls_key: None,
            payout_threshold: "1000000000000000".into(),
            dry_run_payouts: true,
            start_difficulty: 65_536,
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
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        loop {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "stratum closed");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&buf[..=i]).trim().to_string();
                return serde_json::from_str(&line).unwrap();
            }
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
}
