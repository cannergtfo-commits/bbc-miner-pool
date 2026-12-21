//! BBC mining pool server library: work, shares, PPLNS, payouts, persistence.

pub mod config;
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
    MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, MATURITY_BLOCKS, decode_mainnet, encode_mainnet,
};
use bbc_pow::{PowAlgorithm, ProgPow094};
use bbc_sdk::sign;
use bbc_types::encode::Canonical;
use bbc_types::{Action, Amount, TxBody};
use config::Config;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::Store;
use work::PoolWork;

/// Submitted share fields from `mining.submit`.
struct ShareSubmit<'a> {
    address: &'a str,
    job_id: &'a str,
    nonce: u64,
    mix_hex: &'a str,
    difficulty: u64,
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
    pub fn new(cfg: Config) -> Result<Self, String> {
        decode_mainnet(&cfg.payout_address).map_err(|e| e.to_string())?;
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

    /// Refresh the template if the tip moved.
    pub fn refresh_if_needed(&self, tip_height: u64) -> Result<bool, String> {
        let current = self.work.lock().map_err(|_| "work lock")?.clone();
        if !work::tip_changed(current.as_ref(), tip_height) {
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
        {
            let mut seen = self.seen.lock().map_err(|_| "seen")?;
            if !seen.insert((work.template.clone(), share.nonce)) {
                return Err("duplicate share".into());
            }
        }
        let mix_bytes = hex::decode(share.mix_hex.strip_prefix("0x").unwrap_or(share.mix_hex))
            .map_err(|_| "bad mix")?;
        let mix_arr: [u8; 32] = mix_bytes.try_into().map_err(|_| "mix length")?;
        let out = self
            .algo
            .evaluate(&work.pow_preimage, work.height, share.nonce)
            .map_err(|e| e.to_string())?;
        if out.mix_hash != Hash32(mix_arr) {
            return Err("bad mix".into());
        }
        let share_t = share_target(share.difficulty).0;
        if !hash_meets_target(out.value, share_t) {
            return Err("low difficulty share".into());
        }
        self.store.insert_share(
            share.address,
            &work.template,
            share.nonce,
            share.difficulty,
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
                self.store
                    .insert_block(work.height, &work.template, share.nonce, work.reward)?;
                let shares = self.store.recent_shares(self.cfg.pplns_window)?;
                for c in pplns::split(work.reward, &shares) {
                    self.store.credit_immature(
                        &c.address,
                        work.height,
                        c.amount,
                        work.height.saturating_add(MATURITY_BLOCKS),
                    )?;
                }
            }
        }
        Ok(block)
    }

    /// Mature balances at `height`.
    pub fn mature(&self, height: u64) -> Result<(), String> {
        self.store.mature(height)
    }

    /// Stats JSON.
    pub fn stats_json(&self) -> Result<Value, String> {
        let s = self.store.stats()?;
        let height = self.current_work().map(|w| w.height).unwrap_or(0);
        let window = 60u64;
        let since = Self::now().saturating_sub(window);
        let diff = self.store.difficulty_since(since)?;
        // Share difficulty `d` targets `floor((2^256-1)/d)`, so expected hashes ≈ d.
        let hashrate = diff / window.max(1);
        Ok(json!({
            "height": height,
            "hashrate_hps": hashrate,
            "workers": s.workers,
            "shares": s.shares,
            "blocks": s.blocks,
            "miners": s.miners,
        }))
    }

    /// Store handle for payouts.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// RPC handle.
    pub fn rpc(&self) -> &RpcClient {
        &self.rpc
    }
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

fn handle_stratum(
    pool: &Pool,
    req: &StratumRequest,
    authorized: &mut Option<String>,
    difficulty: &mut u64,
    range: nonce::NonceRange,
    share_times: &mut VecDeque<u64>,
) -> Result<Option<StratumResponse>, String> {
    match req.method.as_str() {
        "mining.subscribe" => Ok(Some(StratumResponse {
            id: req.id.clone(),
            result: Some(json!([[["mining.notify", "bbc-pool"]], "00", 0])),
            error: None,
        })),
        "mining.authorize" => {
            let user = req.params.first().and_then(Value::as_str).unwrap_or("");
            let addr = user.split('.').next().unwrap_or(user);
            if decode_mainnet(addr).is_err() {
                return Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([24, "invalid bbc1 address", Value::Null])),
                }));
            }
            pool.store.touch_worker(addr, *difficulty, Pool::now())?;
            *authorized = Some(addr.to_string());
            Ok(Some(StratumResponse {
                id: req.id.clone(),
                result: Some(json!(true)),
                error: None,
            }))
        }
        "mining.submit" => {
            let Some(addr) = authorized.clone() else {
                return Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([24, "unauthorized", Value::Null])),
                }));
            };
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
                difficulty: *difficulty,
                range,
            }) {
                Ok(_) => {
                    let now = Pool::now();
                    share_times.push_back(now);
                    while share_times
                        .front()
                        .is_some_and(|t| now.saturating_sub(*t) > 60)
                    {
                        share_times.pop_front();
                    }
                    *difficulty = vardiff::adjust(
                        *difficulty,
                        share_times.len() as u64,
                        pool.cfg.vardiff_shares_per_min,
                    );
                    Ok(Some(StratumResponse {
                        id: req.id.clone(),
                        result: Some(json!(true)),
                        error: None,
                    }))
                }
                Err(e) => Ok(Some(StratumResponse {
                    id: req.id.clone(),
                    result: Some(json!(false)),
                    error: Some(json!([23, e, Value::Null])),
                })),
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

fn push_job<S: Write>(
    pool: &Pool,
    stream: &mut S,
    range: nonce::NonceRange,
    difficulty: u64,
    last_job: &mut u64,
) -> Result<(), String> {
    let seq = pool.job_seq();
    if seq == *last_job {
        return Ok(());
    }
    let Some(job) = current_notify(pool, range) else {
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
    write_json(
        stream,
        &json!({
            "id": null,
            "method": "mining.set_difficulty",
            "params": [difficulty],
        }),
    )?;
    *last_job = seq;
    Ok(())
}

/// Serve one Stratum connection (plain TCP or TLS).
pub fn serve_stratum_io<S: Read + Write>(pool: Arc<Pool>, mut stream: S) -> Result<(), String> {
    let mut buf = Vec::new();
    let mut authorized: Option<String> = None;
    let mut difficulty = pool.cfg.start_difficulty.max(1);
    let prefix = pool.next_prefix();
    let range = partition(prefix);
    let mut tmp = [0u8; 2048];
    let mut last_job = 0u64;
    let mut share_times = VecDeque::new();
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Ok(()),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                if authorized.is_some() {
                    push_job(&pool, &mut stream, range, difficulty, &mut last_job)?;
                }
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
        if buf.len() > 1024 * 1024 {
            return Err("stratum buffer".into());
        }
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            let text = String::from_utf8_lossy(&line);
            let req: StratumRequest = match serde_json::from_str(text.trim()) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let resp = handle_stratum(
                &pool,
                &req,
                &mut authorized,
                &mut difficulty,
                range,
                &mut share_times,
            )?;
            if let Some(r) = resp {
                write_json(&mut stream, &r)?;
            }
            if authorized.is_some() {
                push_job(&pool, &mut stream, range, difficulty, &mut last_job)?;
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

/// Bind and accept Stratum connections. When `tls` is set, each socket is wrapped in TLS.
pub fn listen_stratum(
    pool: Arc<Pool>,
    bind: &str,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), String> {
    let listener = TcpListener::bind(bind).map_err(|e| e.to_string())?;
    for conn in listener.incoming() {
        let stream = conn.map_err(|e| e.to_string())?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let p = pool.clone();
        let tls = tls.clone();
        std::thread::spawn(move || {
            if let Some(cfg) = tls {
                match rustls::ServerConnection::new(cfg) {
                    Ok(conn) => {
                        let tls_stream = rustls::StreamOwned::new(conn, stream);
                        let _ = serve_stratum_io(p, tls_stream);
                    }
                    Err(e) => eprintln!("tls accept: {e}"),
                }
            } else {
                let _ = serve_stratum_conn(p, stream);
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

fn simulate_or_send(
    pool: &Pool,
    kp: &bbc_crypto::sig::signing::MlDsa65Keypair,
    contract: bbc_crypto::Address,
    batch_id: u64,
    list: &[Payout],
    live: bool,
) -> Result<(), String> {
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
    let height = info
        .get("best_height")
        .and_then(Value::as_u64)
        .ok_or("chainInfo.best_height")?;
    let genesis = parse_genesis(genesis_s)?;
    let sender = sign::address(kp);
    let acct = pool
        .rpc
        .get_account(&encode_mainnet(&sender))
        .map_err(|e| e.to_string())?;
    let nonce = acct
        .get("next_nonce")
        .and_then(Value::as_u64)
        .ok_or("account.next_nonce")?;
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
        valid_until: height.saturating_add(120),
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
    if !live {
        return Ok(());
    }
    let res = pool.rpc.send_raw(&hex_tx).map_err(|e| e.to_string())?;
    let txid = res
        .get("txid")
        .and_then(Value::as_str)
        .ok_or("sendRawTransaction.txid")?;
    eprintln!("payout broadcast batch {batch_id} txid={txid}");
    wait_receipt(pool, txid)?;
    for p in list {
        pool.store.mark_paid(&encode_mainnet(&p.to), p.amount)?;
    }
    Ok(())
}

fn wait_receipt(pool: &Pool, txid: &str) -> Result<(), String> {
    for _ in 0..40 {
        if let Ok(r) = pool.rpc.get_receipt(txid) {
            let status = r.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "success" {
                return Ok(());
            }
            if !status.is_empty() && status != "pending" {
                return Err(format!("payout receipt status {status}"));
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    Err("payout receipt not confirmed".into())
}

/// Dry-run or live payout pass. Live mode broadcasts only when `dry_run_payouts` is false.
pub fn run_payouts(pool: &Pool) -> Result<usize, String> {
    let threshold: u128 = pool
        .cfg
        .payout_threshold
        .parse()
        .map_err(|_| "bad payout_threshold")?;
    let rows = pool.store.payable_above(threshold)?;
    let groups = payout::batches(&rows)?;
    if groups.is_empty() {
        return Ok(0);
    }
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
    for g in &groups {
        let batch_id = pool.store.next_batch_id()?;
        eprintln!(
            "payout {} batch {batch_id}: {} recipients, total {}",
            if live { "live" } else { "dry-run" },
            g.len(),
            total_amount(g).unwrap_or(0)
        );
        if let (Some(contract), Some(kp)) = (contract, kp.as_ref()) {
            simulate_or_send(pool, kp, contract, batch_id, g, live)?;
        } else if live {
            return Err("live payouts need payout_contract and payout_key_file".into());
        }
    }
    Ok(groups.len())
}

/// Best-effort SSE reader: returns the latest head height when an event arrives.
pub fn poll_tip(rpc: &RpcClient) -> Result<u64, String> {
    let info = rpc.chain_info().map_err(|e| e.to_string())?;
    info.get("best_height")
        .and_then(Value::as_u64)
        .ok_or_else(|| "chainInfo.best_height".into())
}

/// Read SSE until a head height is parsed, with a short timeout handled by the caller.
pub fn read_sse_height(events_url: &str) -> Result<u64, String> {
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
                return Ok(h);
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
