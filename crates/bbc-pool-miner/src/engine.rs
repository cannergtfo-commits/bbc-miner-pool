//! Stratum session: connect, authorize, mine the assigned nonce partition, submit shares.

use crate::backend::{CpuBackend, MineBackend, backend_from_name};
use crate::tls::{client_config, pool_host};
use bbc_crypto::Hash32;
use bbc_pool_protocol::difficulty::{hash_meets_target, parse_target_hex, share_target};
use bbc_pool_protocol::stratum::{JobNotify, StratumRequest, encode_line};
use bbc_pool_protocol::{decode_mainnet, nonce};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default public pool endpoint.
pub const DEFAULT_POOL: &str = "pool.blazarforce.net:3333";
/// Default inner-loop nonce batch (CPU).
pub const DEFAULT_BATCH: u64 = 32;
/// Nonces per OpenCL/CUDA search.
///
/// Large enough for one GPU launch, and small enough that a difficulty-1 target (every
/// hash is a share) cannot fill the kernel's 256-hit cap and stop the scan early. The
/// OpenCL kernel records at most 4 hits per launch; the pool's vardiff raises difficulty
/// until hits are rare enough that every one is kept and re-verified.
pub const GPU_STEP: u64 = 1 << 20;
/// Maximum CPU threads the engine accepts.
pub const MAX_THREADS: usize = 256;
/// Maximum worker-name length.
pub const MAX_WORKER_LEN: usize = 32;
/// Maximum log lines retained in a snapshot.
pub const MAX_LOG_LINES: usize = 300;
/// Longest log / error string shown to a UI.
pub const MAX_TEXT: usize = 240;

/// User-facing miner settings.
#[derive(Clone, Debug)]
pub struct MinerConfig {
    /// Pool `host:port`.
    pub pool: String,
    /// Mainnet payout address (`bbc1…`).
    pub address: String,
    /// Worker name suffix.
    pub worker: String,
    /// `cpu` | `cuda` | `opencl`.
    pub backend: String,
    /// CPU threads (GPU ignores this).
    pub threads: usize,
    /// GPU device index (`--device`, from OpenCL/CUDA enumeration).
    pub device: usize,
    /// Speak TLS to the pool.
    pub tls: bool,
    /// Optional CA/cert PEM. When TLS is on and this is `None`, Mozilla roots are used.
    pub tls_ca: Option<std::path::PathBuf>,
    /// Nonces hashed per inner loop.
    pub batch: u64,
}

impl Default for MinerConfig {
    fn default() -> Self {
        Self {
            pool: DEFAULT_POOL.into(),
            address: String::new(),
            worker: "cpu0".into(),
            backend: "cpu".into(),
            threads: 1,
            device: 0,
            tls: false,
            tls_ca: None,
            batch: DEFAULT_BATCH,
        }
    }
}

impl MinerConfig {
    /// Validate pool, address, worker, and bounds.
    pub fn validate(&self) -> Result<(), String> {
        validate_pool_addr(&self.pool)?;
        validate_payout_address(&self.address)?;
        sanitize_worker(&self.worker)?;
        match self.backend.as_str() {
            "cpu" | "cuda" | "opencl" => {}
            other => return Err(format!("unknown backend {other}")),
        }
        if self.threads == 0 || self.threads > MAX_THREADS {
            return Err(format!("threads must be between 1 and {MAX_THREADS}"));
        }
        if self.batch == 0 || self.batch > 4096 {
            return Err("batch must be between 1 and 4096".into());
        }
        Ok(())
    }
}

/// Cooperative stop flag shared with the UI.
#[derive(Clone, Debug, Default)]
pub struct SessionControl {
    stop: Arc<AtomicBool>,
}

impl SessionControl {
    /// New running session.
    pub fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Request a clean stop.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Whether stop was requested.
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Shared flag.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }
}

/// One telemetry / log event.
#[derive(Clone, Debug, Serialize)]
pub struct MinerEvent {
    /// Unix seconds.
    pub ts: u64,
    /// `info`, `ok`, `warn`, or `error`.
    pub level: &'static str,
    /// Event kind (`status`, `job`, `hashrate`, `share`, `log`).
    pub kind: &'static str,
    /// Human-readable text.
    pub msg: String,
}

/// Live snapshot for a GUI or JSON poller.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MinerSnapshot {
    /// `idle`, `connecting`, `mining`, `stopped`, `error`.
    pub state: String,
    /// Connection / status line.
    pub status: String,
    /// Pool endpoint.
    pub pool: String,
    /// TLS enabled.
    pub tls: bool,
    /// Payout address.
    pub address: String,
    /// Worker name.
    pub worker: String,
    /// Backend name.
    pub backend: String,
    /// Threads in use.
    pub threads: usize,
    /// Device index.
    pub device: usize,
    /// Current hashrate (H/s).
    pub hashrate: f64,
    /// Accepted shares.
    pub accepted: u64,
    /// Rejected shares.
    pub rejected: u64,
    /// Stale shares.
    pub stale: u64,
    /// Current vardiff difficulty.
    pub difficulty: u64,
    /// Current job height.
    pub height: Option<u64>,
    /// Current job id.
    pub job_id: Option<String>,
    /// Seconds since start.
    pub uptime_secs: u64,
    /// Last error, if any.
    pub last_error: Option<String>,
}

/// Make untrusted text printable and bounded.
pub fn clean_text(s: &str, max: usize) -> String {
    s.chars()
        .take(max)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Decode a mainnet `bbc1…` payout address.
pub fn validate_payout_address(addr: &str) -> Result<String, String> {
    let a = addr.trim();
    if a.is_empty() || a.len() > 128 || !a.is_ascii() {
        return Err("that is not a BBC address".into());
    }
    if !a.starts_with("bbc1") {
        return Err("payout address must start with bbc1".into());
    }
    decode_mainnet(a).map_err(|_| "invalid bech32m payout address".to_string())?;
    Ok(a.to_string())
}

/// Worker names: 1–32 chars of `[A-Za-z0-9._-]`.
pub fn sanitize_worker(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n.len() > MAX_WORKER_LEN {
        return Err("worker name must be 1–32 characters".into());
    }
    if !n
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        return Err("worker name may contain letters, digits, '.', '_' or '-'".into());
    }
    Ok(n.to_string())
}

/// `host:port` with a non-empty host and a numeric port.
pub fn validate_pool_addr(pool: &str) -> Result<(), String> {
    let p = pool.trim();
    if p.is_empty() || p.len() > 256 || p.contains('/') || p.contains(' ') {
        return Err("pool must be host:port".into());
    }
    let (host, port) = if let Some(rest) = p.strip_prefix('[') {
        let (h, rest) = rest
            .split_once(']')
            .ok_or_else(|| "bad IPv6 pool address".to_string())?;
        let port = rest
            .strip_prefix(':')
            .ok_or_else(|| "pool must include a port".to_string())?;
        (h, port)
    } else {
        p.rsplit_once(':')
            .ok_or_else(|| "pool must be host:port".to_string())?
    };
    if host.is_empty() {
        return Err("pool host is empty".into());
    }
    let port: u16 = port
        .parse()
        .map_err(|_| "pool port must be a number".to_string())?;
    if port == 0 {
        return Err("pool port must be at least 1".into());
    }
    Ok(())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_hash(s: &str) -> Result<Hash32, String> {
    let h = s.strip_prefix("0x").unwrap_or(s);
    let b = hex::decode(h).map_err(|_| "bad hash hex")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| "hash must be 32 bytes")?;
    Ok(Hash32(arr))
}

struct Live {
    snap: MinerSnapshot,
    logs: Vec<MinerEvent>,
}

impl Live {
    fn new(cfg: &MinerConfig) -> Self {
        Self {
            snap: MinerSnapshot {
                state: "connecting".into(),
                status: "Connecting to the pool…".into(),
                pool: cfg.pool.clone(),
                tls: cfg.tls,
                address: cfg.address.clone(),
                worker: cfg.worker.clone(),
                backend: cfg.backend.clone(),
                threads: cfg.threads,
                device: cfg.device,
                difficulty: 1,
                ..MinerSnapshot::default()
            },
            logs: Vec::new(),
        }
    }

    fn log(&mut self, level: &'static str, kind: &'static str, msg: &str) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.remove(0);
        }
        self.logs.push(MinerEvent {
            ts: now_secs(),
            level,
            kind,
            msg: clean_text(msg, MAX_TEXT),
        });
    }

    fn snapshot(&self) -> MinerSnapshot {
        self.snap.clone()
    }
}

/// Shared telemetry sink.
#[derive(Clone)]
pub struct Telemetry {
    inner: Arc<Mutex<Live>>,
}

impl Telemetry {
    /// Empty telemetry for `cfg`.
    pub fn new(cfg: &MinerConfig) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Live::new(cfg))),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Live) -> R) -> R {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    /// Current snapshot.
    pub fn snapshot(&self) -> MinerSnapshot {
        self.with(|l| l.snapshot())
    }

    /// Recent log lines.
    pub fn logs(&self) -> Vec<MinerEvent> {
        self.with(|l| l.logs.clone())
    }

    fn log(&self, level: &'static str, kind: &'static str, msg: &str) {
        self.with(|l| l.log(level, kind, msg));
    }

    fn set_state(&self, state: &str, status: &str) {
        self.with(|l| {
            l.snap.state = state.into();
            l.snap.status = clean_text(status, MAX_TEXT);
        });
    }

    fn set_error(&self, msg: &str) {
        self.with(|l| {
            l.snap.state = "error".into();
            l.snap.status = clean_text(msg, MAX_TEXT);
            l.snap.last_error = Some(clean_text(msg, MAX_TEXT));
            l.log("error", "status", msg);
        });
    }
}

/// Run one mining session until `control` is stopped or the pool disconnects.
pub fn run_session(
    cfg: MinerConfig,
    control: SessionControl,
    telemetry: Telemetry,
) -> Result<(), String> {
    cfg.validate()?;
    telemetry.set_state("connecting", "Connecting to the pool…");
    telemetry.log(
        "info",
        "status",
        &format!(
            "Connecting to {} ({})",
            cfg.pool,
            if cfg.tls { "TLS" } else { "plain TCP" }
        ),
    );

    let gpu = if cfg.backend == "cpu" {
        None
    } else {
        match backend_from_name(&cfg.backend, cfg.device) {
            Ok(gpu) => {
                telemetry.log(
                    "info",
                    "status",
                    &format!(
                        "Using {} device {} ({}). The first job builds the epoch DAG on the GPU.",
                        cfg.backend,
                        cfg.device,
                        gpu.device_label()
                    ),
                );
                Some(gpu)
            }
            Err(e) => {
                telemetry.set_error(&e);
                return Err(e);
            }
        }
    };

    let stream = TcpStream::connect(&cfg.pool).map_err(|e| format!("connect pool: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;

    let result = if cfg.tls {
        run_tls(cfg, control.clone(), telemetry.clone(), stream, gpu)
    } else {
        run_io(cfg, control.clone(), telemetry.clone(), stream, gpu)
    };
    if let Err(e) = &result {
        if !control.stopped() {
            telemetry.set_error(e);
        }
    } else {
        telemetry.set_state("stopped", "Mining stopped.");
        telemetry.log("info", "status", "Mining stopped.");
    }
    result
}

fn run_tls(
    cfg: MinerConfig,
    control: SessionControl,
    telemetry: Telemetry,
    stream: TcpStream,
    gpu: Option<Box<dyn MineBackend>>,
) -> Result<(), String> {
    let tls_cfg = client_config(cfg.tls_ca.as_deref())?;
    let host = pool_host(&cfg.pool);
    let name = rustls::pki_types::ServerName::try_from(host)
        .map_err(|e| format!("tls name: {e}"))?
        .to_owned();
    let conn = rustls::ClientConnection::new(tls_cfg, name).map_err(|e| e.to_string())?;
    let tls = rustls::StreamOwned::new(conn, stream);
    run_io(cfg, control, telemetry, tls, gpu)
}

struct JobState {
    difficulty: u64,
    job: Option<JobNotify>,
    accepted: u64,
    rejected: u64,
    stale: u64,
    next_id: u64,
    pending: Vec<u64>,
}

fn run_io<S: Read + Write>(
    cfg: MinerConfig,
    control: SessionControl,
    telemetry: Telemetry,
    stream: S,
    gpu: Option<Box<dyn MineBackend>>,
) -> Result<(), String> {
    let mut writer = stream;
    let user = format!("{}.{}", cfg.address, cfg.worker);
    write_req(
        &mut writer,
        1,
        "mining.subscribe",
        vec![json!("bbc-pool-miner/0.1")],
    )?;
    let mut reader_buf = Vec::new();
    let _ = read_line(&mut writer, &mut reader_buf, &control)?;
    write_req(
        &mut writer,
        2,
        "mining.authorize",
        vec![json!(user.clone()), json!("x")],
    )?;
    let auth = read_line(&mut writer, &mut reader_buf, &control)?;
    if !authorize_ok(&auth) {
        return Err("pool rejected authorization".into());
    }
    telemetry.set_state("mining", "Authorized. Waiting for a job…");
    telemetry.log("ok", "status", "Authorized with the pool.");

    let cpu = if gpu.is_none() {
        Some(CpuBackend::new()?)
    } else {
        None
    };
    let threads = if gpu.is_some() { 1 } else { cfg.threads.max(1) };

    let state = Arc::new(Mutex::new(JobState {
        difficulty: 1,
        job: None,
        accepted: 0,
        rejected: 0,
        stale: 0,
        next_id: 3,
        pending: Vec::new(),
    }));
    let hashes = Arc::new(AtomicU64::new(0));
    let found: Arc<Mutex<Vec<(JobNotify, crate::backend::Candidate)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    let stop = control.flag();
    let worker_fatal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let mut workers = Vec::new();
    if let Some(gpu) = gpu {
        let state = state.clone();
        let hashes = hashes.clone();
        let found = found.clone();
        let stop = stop.clone();
        let fatal = worker_fatal.clone();
        workers.push(std::thread::spawn(move || {
            worker_loop(gpu, 0, 1, GPU_STEP, state, hashes, found, stop, true, fatal);
        }));
    } else if let Some(cpu) = cpu {
        for t in 0..threads {
            let cpu = cpu.clone();
            let state = state.clone();
            let hashes = hashes.clone();
            let found = found.clone();
            let stop = stop.clone();
            let fatal = worker_fatal.clone();
            let batch = cfg.batch;
            workers.push(std::thread::spawn(move || {
                worker_loop(
                    Box::new(cpu),
                    t,
                    threads,
                    batch,
                    state,
                    hashes,
                    found,
                    stop,
                    false,
                    fatal,
                );
            }));
        }
    }

    let mut last_hash_report = Instant::now();
    let mut last_hashes = 0u64;
    while !control.stopped() {
        if let Some(e) = worker_fatal
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
        {
            telemetry.set_error(&e);
            stop.store(true, Ordering::SeqCst);
            join_workers(workers);
            return Err(e);
        }
        match read_line_opt(&mut writer, &mut reader_buf) {
            Ok(Some(line)) => {
                handle_line(&line, &state, &telemetry)?;
            }
            Ok(None) => {}
            Err(e) if e.contains("timed out") || e.contains("WouldBlock") => {}
            Err(e) => {
                stop.store(true, Ordering::SeqCst);
                join_workers(workers);
                return Err(e);
            }
        }

        let submits: Vec<(JobNotify, crate::backend::Candidate)> = {
            let mut q = found.lock().unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        for (job, cand) in submits {
            if !nonce::contains(
                nonce::NonceRange {
                    prefix: nonce::prefix_of(job.nonce_start),
                    start: job.nonce_start,
                    count: job.nonce_count,
                },
                cand.nonce,
            ) {
                continue;
            }
            let mix = hex::encode(cand.mix.0);
            let id = {
                let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                let id = g.next_id;
                g.next_id = g.next_id.saturating_add(1);
                g.pending.push(id);
                id
            };
            write_req(
                &mut writer,
                id,
                "mining.submit",
                vec![
                    json!(user.clone()),
                    json!(job.job_id),
                    json!(cand.nonce.to_string()),
                    json!(mix),
                ],
            )?;
            telemetry.log(
                "info",
                "share",
                &format!("Submitted share nonce={}", cand.nonce),
            );
            if let Some(net) = parse_target_hex(&job.target)
                && hash_meets_target(cand.value, net)
            {
                telemetry.log(
                    "ok",
                    "share",
                    &format!("Found a network-target candidate nonce={}", cand.nonce),
                );
            }
        }

        if last_hash_report.elapsed() >= Duration::from_secs(1) {
            let total = hashes.load(Ordering::Relaxed);
            let delta = total.saturating_sub(last_hashes);
            last_hashes = total;
            let secs = last_hash_report.elapsed().as_secs_f64().max(0.001);
            last_hash_report = Instant::now();
            let rate = delta as f64 / secs;
            let (diff, job, acc, rej, stale) = {
                let g = state.lock().unwrap_or_else(|e| e.into_inner());
                (g.difficulty, g.job.clone(), g.accepted, g.rejected, g.stale)
            };
            telemetry.with(|l| {
                l.snap.hashrate = rate;
                l.snap.difficulty = diff;
                l.snap.accepted = acc;
                l.snap.rejected = rej;
                l.snap.stale = stale;
                l.snap.uptime_secs = started.elapsed().as_secs();
                if let Some(j) = job {
                    l.snap.height = Some(j.height);
                    l.snap.job_id = Some(j.job_id);
                    l.snap.status = format!("Mining · block {}", l.snap.height.unwrap_or(0));
                    l.snap.state = "mining".into();
                }
            });
        }
    }

    stop.store(true, Ordering::SeqCst);
    join_workers(workers);
    if let Some(e) = worker_fatal
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
    {
        telemetry.set_error(&e);
        return Err(e);
    }
    Ok(())
}

fn join_workers(workers: Vec<std::thread::JoinHandle<()>>) {
    for w in workers {
        let _ = w.join();
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    mut backend: Box<dyn MineBackend>,
    index: usize,
    threads: usize,
    batch: u64,
    state: Arc<Mutex<JobState>>,
    hashes: Arc<AtomicU64>,
    found: Arc<Mutex<Vec<(JobNotify, crate::backend::Candidate)>>>,
    stop: Arc<AtomicBool>,
    fatal_on_error: bool,
    fatal: Arc<Mutex<Option<String>>>,
) {
    let mut cursor = 0u64;
    let mut last_job = String::new();
    while !stop.load(Ordering::Relaxed) {
        let (job, difficulty) = {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            (g.job.clone(), g.difficulty)
        };
        let Some(j) = job else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if j.job_id != last_job {
            last_job = j.job_id.clone();
            cursor = 0;
        }
        let Ok(pre) = parse_hash(&j.pow_preimage) else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let Some(net) = parse_target_hex(&j.target) else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let share = share_target(difficulty).0;
        let target = if share > net { share } else { net };
        let slice = thread_slice(j.nonce_start, j.nonce_count, index, threads);
        if slice.1 == 0 {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if cursor < slice.0 || cursor >= slice.0.saturating_add(slice.1) {
            cursor = slice.0;
        }
        let remain = slice.0.saturating_add(slice.1).saturating_sub(cursor);
        let n = batch.min(remain).max(1);
        match backend.search(&pre, j.height, cursor, n, target) {
            Ok(cands) => {
                hashes.fetch_add(n, Ordering::Relaxed);
                cursor = cursor.wrapping_add(n);
                if !cands.is_empty() {
                    let mut q = found.lock().unwrap_or_else(|e| e.into_inner());
                    for c in cands {
                        q.push((j.clone(), c));
                    }
                }
            }
            Err(e) => {
                if fatal_on_error {
                    let mut slot = fatal.lock().unwrap_or_else(|err| err.into_inner());
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                    stop.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn thread_slice(start: u64, count: u64, index: usize, threads: usize) -> (u64, u64) {
    let threads = threads.max(1) as u64;
    let index = index as u64;
    let base = count / threads;
    let extra = count % threads;
    let offset = index.saturating_mul(base) + index.min(extra);
    let len = base + u64::from(index < extra);
    (start.saturating_add(offset), len)
}

fn authorize_ok(line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    v.get("result").and_then(Value::as_bool) == Some(true)
}

fn handle_line(
    line: &str,
    state: &Arc<Mutex<JobState>>,
    telemetry: &Telemetry,
) -> Result<(), String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("stratum json: {e}"))?;
    if let Some(method) = v.get("method").and_then(Value::as_str) {
        let params = v
            .get("params")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match method {
            "mining.notify" => {
                if let Some(n) = JobNotify::from_params(&params) {
                    telemetry.log(
                        "info",
                        "job",
                        &format!("New job {} at height {}", n.job_id, n.height),
                    );
                    telemetry.with(|l| {
                        l.snap.height = Some(n.height);
                        l.snap.job_id = Some(n.job_id.clone());
                    });
                    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                    g.job = Some(n);
                }
            }
            "mining.set_difficulty" => {
                if let Some(d) = params.first().and_then(|x| {
                    x.as_u64()
                        .or_else(|| x.as_f64().map(|f| f as u64))
                        .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                }) {
                    let d = d.max(1);
                    telemetry.with(|l| l.snap.difficulty = d);
                    telemetry.log("info", "job", &format!("Pool set difficulty {d}"));
                    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                    g.difficulty = d;
                }
            }
            _ => {}
        }
        return Ok(());
    }

    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = g.pending.iter().position(|x| *x == id) {
            g.pending.remove(pos);
            let ok = v.get("result").and_then(Value::as_bool) == Some(true);
            if ok {
                g.accepted = g.accepted.saturating_add(1);
                drop(g);
                telemetry.log("ok", "share", "Share accepted.");
            } else {
                let err = v
                    .get("error")
                    .and_then(|e| e.get(1))
                    .and_then(Value::as_str)
                    .unwrap_or("rejected");
                let stale = err.contains("stale");
                if stale {
                    g.stale = g.stale.saturating_add(1);
                } else {
                    g.rejected = g.rejected.saturating_add(1);
                }
                drop(g);
                telemetry.log(
                    if stale { "warn" } else { "error" },
                    "share",
                    &format!("Share {}: {err}", if stale { "stale" } else { "rejected" }),
                );
            }
        }
    }
    Ok(())
}

fn write_req<W: Write>(w: &mut W, id: u64, method: &str, params: Vec<Value>) -> Result<(), String> {
    let req = StratumRequest {
        id: Some(json!(id)),
        method: method.into(),
        params,
    };
    let line = encode_line(&req).map_err(|e| e.to_string())?;
    w.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())
}

fn read_line<S: Read>(
    s: &mut S,
    scratch: &mut Vec<u8>,
    control: &SessionControl,
) -> Result<String, String> {
    loop {
        if control.stopped() {
            return Err("stopped".into());
        }
        if let Some(line) = take_line(scratch) {
            return Ok(line);
        }
        let mut tmp = [0u8; 1024];
        match s.read(&mut tmp) {
            Ok(0) => return Err("pool closed the connection".into()),
            Ok(n) => {
                scratch.extend_from_slice(&tmp[..n]);
                if scratch.len() > 1024 * 1024 {
                    return Err("stratum line too long".into());
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn read_line_opt<S: Read>(s: &mut S, scratch: &mut Vec<u8>) -> Result<Option<String>, String> {
    if let Some(line) = take_line(scratch) {
        return Ok(Some(line));
    }
    let mut tmp = [0u8; 1024];
    match s.read(&mut tmp) {
        Ok(0) => Err("pool closed the connection".into()),
        Ok(n) => {
            scratch.extend_from_slice(&tmp[..n]);
            if scratch.len() > 1024 * 1024 {
                return Err("stratum line too long".into());
            }
            Ok(take_line(scratch))
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::TimedOut
                || e.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Ok(None)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn take_line(scratch: &mut Vec<u8>) -> Option<String> {
    if let Some(i) = scratch.iter().position(|b| *b == b'\n') {
        let line = scratch.drain(..=i).collect::<Vec<_>>();
        let s = String::from_utf8_lossy(&line).trim().to_string();
        Some(s)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_crypto::Address;
    use bbc_pool_protocol::encode_mainnet;

    #[test]
    fn validates_pool_worker_and_address() {
        assert!(validate_pool_addr(DEFAULT_POOL).is_ok());
        assert!(validate_pool_addr("127.0.0.1:3333").is_ok());
        assert!(validate_pool_addr("no-port").is_err());
        assert!(sanitize_worker("rig-1").is_ok());
        assert!(sanitize_worker("bad name").is_err());
        let addr = encode_mainnet(&Address([0x42; 32]));
        assert!(validate_payout_address(&addr).is_ok());
        assert!(validate_payout_address("bbc1invalid").is_err());
        assert!(validate_payout_address("tbbc1qqqq").is_err());
    }

    #[test]
    fn thread_slice_covers_partition() {
        let start = 100u64;
        let count = 10u64;
        let mut seen = 0u64;
        for i in 0..3 {
            let (s, n) = thread_slice(start, count, i, 3);
            assert!(s >= start);
            seen += n;
        }
        assert_eq!(seen, count);
    }

    #[test]
    fn clean_text_strips_controls() {
        assert_eq!(clean_text("a\nb\u{1b}c", 10), "a?b?c");
        assert_eq!(clean_text(&"x".repeat(20), 4).len(), 4);
    }
}
