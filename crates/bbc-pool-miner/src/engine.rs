//! Stratum session: connect, authorize, mine the assigned nonce partition, submit shares.

use crate::backend::{
    Candidate, CpuBackend, GPU_VERIFY_QUEUE, MineBackend, RawGpuHit, backend_from_name,
    mainnet_verifier, verify_gpu_nonce,
};
use crate::tls::{client_config, pool_host};
use crate::usage::{
    DEFAULT_USAGE, clamp_usage, idle_after_work, parse_usage, scaled_cpu_batch, scaled_gpu_batch,
};
use bbc_crypto::Hash32;
use bbc_pool_protocol::difficulty::{hash_meets_target, parse_target_hex, share_target};
use bbc_pool_protocol::stratum::{JobNotify, StratumRequest, encode_line};
use bbc_pool_protocol::{decode_mainnet, nonce};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long one TCP connect attempt may block before Stop is checked again.
///
/// `TcpStream::connect` (and a long `connect_timeout`) cannot be interrupted. On Windows the
/// default SYN timeout is long enough that Stop appears to do nothing. Short attempts keep
/// the worst wait under a second.
const CONNECT_ATTEMPT: Duration = Duration::from_millis(500);
/// Read timeout while waiting for the next Stratum line. Stop also shuts the socket down so
/// a blocked read returns immediately; the timeout is the backup if shutdown races.
const READ_SLICE: Duration = Duration::from_millis(200);
/// Default public GPU / high-hashrate pool endpoint.
pub const DEFAULT_POOL: &str = "pool.blazarforce.net:3333";
/// Default public CPU / AI-agent pool endpoint.
pub const DEFAULT_CPU_POOL: &str = "pool.blazarforce.net:3334";
/// Default inner-loop nonce batch (CPU).
pub const DEFAULT_BATCH: u64 = 32;
/// Nonces per OpenCL/CUDA search.
///
/// 4,194,304 nonces is `bbc-miner-gpu`'s `LAUNCH_MAX`. The device library then sizes each
/// OpenCL launch to about 100 ms (~1.8M nonces on an 18 MH/s GPU) instead of cutting every
/// launch short. The pool's vardiff raises difficulty until hits are rare enough that the
/// kernel's 256-hit cap does not stop the scan early.
pub const GPU_STEP: u64 = 1 << 22;
/// GPU hashes between Stop, `mining.set_difficulty`, and new-job checks.
///
/// Matches [`GPU_STEP`] so `miner.search` can run full adaptive launches across a 4M-nonce
/// range. At 18 MH/s that range finishes in about 230 ms, so Stop Mining and a job or
/// difficulty change still abort between searches. The worker returns here so a difficulty
/// raise or a new job drops the rest of the old batch instead of submitting it.
pub const GPU_CHECK_CHUNK: u64 = 1 << 22;
/// How long the share verifier waits on the hit channel before re-checking Stop.
const VERIFY_RECV_SLICE: Duration = Duration::from_millis(50);
/// Shares written per Stratum turn. The next turn reads `mining.set_difficulty` before
/// any further submit, so a diff-1 OpenCL burst cannot flood the pool.
const SUBMIT_BATCH: usize = 4;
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
    /// GPU usage percent (`1..=100`). Live-adjustable while mining.
    pub gpu_usage: u8,
    /// CPU usage percent (`1..=100`). Live-adjustable while mining.
    pub cpu_usage: u8,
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
            gpu_usage: DEFAULT_USAGE,
            cpu_usage: DEFAULT_USAGE,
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
        parse_usage(u32::from(self.gpu_usage))?;
        parse_usage(u32::from(self.cpu_usage))?;
        Ok(())
    }
}

struct ControlInner {
    /// Set for a user stop and for a fatal worker unwind.
    stop: AtomicBool,
    /// Set only when the user (or the UI) asked to stop.
    user_stop: AtomicBool,
    /// Pause hashing without dropping the Stratum connection.
    paused: AtomicBool,
    /// Live GPU usage percent.
    gpu_usage: std::sync::atomic::AtomicU8,
    /// Live CPU usage percent.
    cpu_usage: std::sync::atomic::AtomicU8,
    /// Bumped on pause, usage, job, or difficulty so paced sleeps wake immediately.
    work_epoch: AtomicU64,
    parker: Mutex<()>,
    wake: Condvar,
    /// Clone of the live stratum socket. `shutdown` on it unblocks a read on the original,
    /// which is what Windows can do for a thread. There is no child process to kill.
    stream: Mutex<Option<TcpStream>>,
}

/// Cooperative stop shared with the UI.
///
/// The miner runs in-process. Stop sets a flag, wakes backoff sleeps, and shuts down the
/// stratum TCP socket so a blocked `read` returns. That works on Windows, where
/// `SIGTERM` / `Ctrl-C` / process-tree kill do not reach a thread blocked in Winsock.
#[derive(Clone)]
pub struct SessionControl {
    inner: Arc<ControlInner>,
}

impl Default for SessionControl {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SessionControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionControl")
            .field("stopped", &self.stopped())
            .field("user_stopped", &self.user_stopped())
            .finish()
    }
}

impl SessionControl {
    /// New running session.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ControlInner {
                stop: AtomicBool::new(false),
                user_stop: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                gpu_usage: std::sync::atomic::AtomicU8::new(DEFAULT_USAGE),
                cpu_usage: std::sync::atomic::AtomicU8::new(DEFAULT_USAGE),
                work_epoch: AtomicU64::new(0),
                parker: Mutex::new(()),
                wake: Condvar::new(),
                stream: Mutex::new(None),
            }),
        }
    }

    /// Request a clean stop and wake every blocked wait.
    pub fn stop(&self) {
        self.inner.user_stop.store(true, Ordering::SeqCst);
        self.unwind();
    }

    /// Whether stop was requested (user or fatal unwind).
    pub fn stopped(&self) -> bool {
        self.inner.stop.load(Ordering::SeqCst)
    }

    /// Whether the user asked to stop.
    pub fn user_stopped(&self) -> bool {
        self.inner.user_stop.load(Ordering::SeqCst)
    }

    /// Flag the search loops poll between nonce chunks.
    pub fn stop_flag(&self) -> &AtomicBool {
        &self.inner.stop
    }

    /// Apply the starting usage from `cfg`.
    pub fn apply_config(&self, cfg: &MinerConfig) {
        self.set_gpu_usage(cfg.gpu_usage);
        self.set_cpu_usage(cfg.cpu_usage);
    }

    /// Pause hashing. The Stratum session stays connected.
    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::SeqCst);
        self.notify_work();
    }

    /// Resume hashing after [`Self::pause`].
    pub fn resume(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
        self.notify_work();
    }

    /// Whether hashing is paused.
    pub fn paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }

    /// Live GPU usage percent.
    pub fn gpu_usage(&self) -> u8 {
        clamp_usage(u32::from(self.inner.gpu_usage.load(Ordering::SeqCst)))
    }

    /// Live CPU usage percent.
    pub fn cpu_usage(&self) -> u8 {
        clamp_usage(u32::from(self.inner.cpu_usage.load(Ordering::SeqCst)))
    }

    /// Change GPU usage without restarting. Wakes paced sleeps.
    pub fn set_gpu_usage(&self, usage: u8) {
        self.inner
            .gpu_usage
            .store(clamp_usage(u32::from(usage)), Ordering::SeqCst);
        self.notify_work();
    }

    /// Change CPU usage without restarting. Wakes paced sleeps.
    pub fn set_cpu_usage(&self, usage: u8) {
        self.inner
            .cpu_usage
            .store(clamp_usage(u32::from(usage)), Ordering::SeqCst);
        self.notify_work();
    }

    /// Current work epoch. Sleepers snapshot this and wake when it moves.
    pub fn work_epoch(&self) -> u64 {
        self.inner.work_epoch.load(Ordering::SeqCst)
    }

    /// Wake workers waiting on a duty-cycle sleep, pause, or idle job poll.
    pub fn notify_work(&self) {
        self.inner.work_epoch.fetch_add(1, Ordering::SeqCst);
        let guard = self
            .inner
            .parker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.inner.wake.notify_all();
        drop(guard);
    }

    /// Unblock workers after a fatal error without marking the stop as a user stop.
    fn unwind(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::SeqCst);
        self.notify_work();
        self.shutdown_stream();
    }

    /// Sleep until `dur` elapses or stop is requested. Returns `true` when stopped.
    pub fn wait_for_stop(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        let mut guard = self
            .inner
            .parker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if self.inner.stop.load(Ordering::SeqCst) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .inner
                .wake
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
    }

    /// Sleep until `dur` elapses, stop is requested, or the work epoch moves.
    ///
    /// Returns `true` when stopped. A new job, live usage change, pause, or resume
    /// returns `false` immediately so the worker does not mine a stale slice.
    pub fn wait_interruptible(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        let mut guard = self
            .inner
            .parker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let start_epoch = self.work_epoch();
        loop {
            if self.inner.stop.load(Ordering::SeqCst) {
                return true;
            }
            if self.work_epoch() != start_epoch {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .inner
                .wake
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
    }

    /// Remember a clone of `stream` so [`Self::stop`] can shut it down.
    fn attach_stream(&self, stream: &TcpStream) -> Result<(), String> {
        let cloned = stream.try_clone().map_err(|e| format!("socket: {e}"))?;
        if self.stopped() {
            let _ = cloned.shutdown(Shutdown::Both);
            let _ = stream.shutdown(Shutdown::Both);
            return Err("stopped".into());
        }
        {
            let mut slot = self
                .inner
                .stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *slot = Some(cloned);
        }
        if self.stopped() {
            self.shutdown_stream();
            return Err("stopped".into());
        }
        Ok(())
    }

    fn detach_stream(&self) {
        let mut slot = self
            .inner
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = None;
    }

    /// Clear a disconnect unwind so the UI can wait out a backoff on this same control.
    ///
    /// A user stop that arrives while this runs is left in place.
    fn disarm(&self) {
        let _guard = self
            .inner
            .parker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.inner.user_stop.load(Ordering::SeqCst) {
            self.inner.stop.store(false, Ordering::SeqCst);
        }
    }

    fn shutdown_stream(&self) {
        let slot = self
            .inner
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(stream) = slot.as_ref() {
            let _ = stream.shutdown(Shutdown::Both);
        }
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
    /// Active GPU usage percent.
    pub gpu_usage: u8,
    /// Active CPU usage percent.
    pub cpu_usage: u8,
    /// Hashing paused; Stratum stays connected.
    pub paused: bool,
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
    /// Pool fee in basis points, when the pool reported it.
    pub pool_fee_bps: Option<u16>,
    /// Pool fee percent text, when the pool reported it.
    pub pool_fee_percent: Option<String>,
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

/// `host` and port from `host:port` (IPv6 in brackets is allowed).
fn pool_endpoint(pool: &str) -> Result<(String, u16), String> {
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
        (h.to_string(), port)
    } else {
        let (h, port) = p
            .rsplit_once(':')
            .ok_or_else(|| "pool must be host:port".to_string())?;
        (h.to_string(), port)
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
    Ok((host, port))
}

/// `host:port` with a non-empty host and a numeric port.
pub fn validate_pool_addr(pool: &str) -> Result<(), String> {
    pool_endpoint(pool).map(|_| ())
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
                gpu_usage: clamp_usage(u32::from(cfg.gpu_usage)),
                cpu_usage: clamp_usage(u32::from(cfg.cpu_usage)),
                paused: false,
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
            if state != "mining" {
                l.snap.hashrate = 0.0;
            }
            if state != "paused" {
                l.snap.paused = false;
            }
        });
    }

    fn set_error(&self, msg: &str) {
        self.with(|l| {
            l.snap.state = "error".into();
            l.snap.status = clean_text(msg, MAX_TEXT);
            l.snap.last_error = Some(clean_text(msg, MAX_TEXT));
            l.snap.hashrate = 0.0;
            l.log("error", "status", msg);
        });
    }

    /// UI asked to stop. Does not overwrite a terminal state.
    pub fn begin_stopping(&self) {
        self.with(|l| match l.snap.state.as_str() {
            "idle" | "error" => {}
            _ => {
                l.snap.state = "stopping".into();
                l.snap.status = "Stopping…".into();
                l.snap.hashrate = 0.0;
                l.log("info", "status", "Stopping…");
            }
        });
    }

    /// Unexpected disconnect. The UI retries with backoff; Stop wakes that wait.
    pub fn note_retry(&self, reason: &str) {
        let msg = format!("Disconnected: {reason}. Reconnecting…");
        self.set_state("connecting", "Reconnecting to the pool…");
        self.log("warn", "status", &msg);
    }

    /// Live usage changed while the session is running.
    pub fn note_usage(&self, gpu_usage: u8, cpu_usage: u8) {
        self.with(|l| {
            l.snap.gpu_usage = clamp_usage(u32::from(gpu_usage));
            l.snap.cpu_usage = clamp_usage(u32::from(cpu_usage));
            let gpu = l.snap.backend != "cpu";
            let usage = if gpu {
                l.snap.gpu_usage
            } else {
                l.snap.cpu_usage
            };
            l.log(
                "info",
                "status",
                &format!("{} usage set to {usage}%.", if gpu { "GPU" } else { "CPU" }),
            );
        });
    }

    /// Pause or resume hashing without dropping the pool connection.
    pub fn note_pause(&self, paused: bool) {
        self.with(|l| {
            l.snap.paused = paused;
            if paused {
                l.snap.state = "paused".into();
                l.snap.status = "Paused".into();
                l.snap.hashrate = 0.0;
                l.log("info", "status", "Mining paused.");
            } else if l.snap.state == "paused" {
                l.snap.state = "mining".into();
                l.snap.status = "Resumed. Waiting for work…".into();
                l.log("ok", "status", "Mining resumed.");
            }
        });
    }

    /// Session has left the mining loop.
    pub fn mark_idle(&self) {
        self.with(|l| {
            if l.snap.state == "idle" {
                return;
            }
            l.snap.state = "idle".into();
            l.snap.status = "Idle".into();
            l.snap.hashrate = 0.0;
            l.log("info", "status", "Mining stopped.");
        });
    }
}

/// CPU or GPU workers that stay alive across Stratum reconnects.
///
/// Opening an OpenCL device and building the epoch DAG is expensive. The UI keeps one
/// runtime for the whole Start Mining period and only drops it when the user clicks Stop.
pub struct SessionRuntime {
    shared: Shared,
    workers: Vec<std::thread::JoinHandle<()>>,
    verifier: Option<JoinHandle<()>>,
    verify_tx: Option<SyncSender<VerifyJob>>,
}

impl SessionRuntime {
    /// Open the backend and spawn search workers. The GPU DAG is built on the first job.
    pub fn start(
        cfg: &MinerConfig,
        control: &SessionControl,
        telemetry: &Telemetry,
    ) -> Result<Self, String> {
        if let Err(e) = cfg.validate() {
            telemetry.set_error(&e);
            control.unwind();
            return Err(e);
        }
        control.apply_config(cfg);
        telemetry.with(|l| {
            l.snap.gpu_usage = control.gpu_usage();
            l.snap.cpu_usage = control.cpu_usage();
            l.snap.paused = control.paused();
        });
        let gpu = if cfg.backend == "cpu" {
            None
        } else {
            match backend_from_name(&cfg.backend, cfg.device) {
                Ok(gpu) => {
                    telemetry.log(
                        "info",
                        "status",
                        &format!(
                            "Using {} device {} ({}). GPU usage {}%. The first job builds the epoch DAG on the GPU.",
                            cfg.backend,
                            cfg.device,
                            gpu.device_label(),
                            control.gpu_usage()
                        ),
                    );
                    Some(gpu)
                }
                Err(e) => {
                    telemetry.set_error(&e);
                    control.unwind();
                    return Err(e);
                }
            }
        };

        let fatal = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(JobState::new()));
        let hashes = Arc::new(AtomicU64::new(0));
        let found = Arc::new(Mutex::new(Vec::new()));
        let started = Instant::now();
        let mut workers = Vec::new();
        let mut verifier = None;
        let mut verify_tx = None;
        if let Some(gpu) = gpu {
            let (tx, rx) = mpsc::sync_channel(GPU_VERIFY_QUEUE);
            match spawn_share_verifier(
                rx,
                state.clone(),
                found.clone(),
                control.clone(),
                fatal.clone(),
            ) {
                Ok(handle) => {
                    verifier = Some(handle);
                    verify_tx = Some(tx.clone());
                }
                Err(e) => {
                    telemetry.set_error(&e);
                    control.unwind();
                    return Err(e);
                }
            }
            let state = state.clone();
            let hashes = hashes.clone();
            let found = found.clone();
            let control = control.clone();
            let fatal = fatal.clone();
            workers.push(std::thread::spawn(move || {
                worker_loop(
                    gpu,
                    0,
                    1,
                    GPU_STEP,
                    state,
                    hashes,
                    found,
                    control,
                    true,
                    fatal,
                    Some(tx),
                );
            }));
        } else {
            let cpu = match CpuBackend::new() {
                Ok(cpu) => cpu,
                Err(e) => {
                    telemetry.set_error(&e);
                    control.unwind();
                    return Err(e);
                }
            };
            telemetry.log(
                "info",
                "status",
                &format!(
                    "Using CPU with {} thread(s). CPU usage {}%.",
                    cfg.threads.max(1),
                    control.cpu_usage()
                ),
            );
            let threads = cfg.threads.max(1);
            for index in 0..threads {
                let cpu = cpu.clone();
                let state = state.clone();
                let hashes = hashes.clone();
                let found = found.clone();
                let control = control.clone();
                let fatal = fatal.clone();
                let batch = cfg.batch;
                workers.push(std::thread::spawn(move || {
                    worker_loop(
                        Box::new(cpu),
                        index,
                        threads,
                        batch,
                        state,
                        hashes,
                        found,
                        control,
                        false,
                        fatal,
                        None,
                    );
                }));
            }
        }
        Ok(Self {
            shared: Shared {
                state,
                hashes,
                found,
                fatal,
                started,
            },
            workers,
            verifier,
            verify_tx,
        })
    }

    /// Connect, authorize, and mine until the pool drops the socket or Stop is requested.
    ///
    /// A retryable disconnect leaves the GPU workers running with no current job.
    pub fn run_connection(
        &self,
        cfg: &MinerConfig,
        control: &SessionControl,
        telemetry: &Telemetry,
    ) -> Result<(), String> {
        let outcome = (|| {
            if control.user_stopped() {
                return Ok(());
            }
            if let Some(e) = take_fatal(&self.shared.fatal) {
                return if control.user_stopped() {
                    Ok(())
                } else {
                    Err(e)
                };
            }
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
            let stream = match connect_pool(&cfg.pool, control) {
                Ok(stream) => stream,
                Err(e) if io_stopped(control, &e) => return Ok(()),
                Err(e) => return Err(e),
            };
            if let Err(e) = prepare_stream(&stream, control) {
                if io_stopped(control, &e) {
                    return Ok(());
                }
                return Err(e);
            }
            let exit = if cfg.tls {
                run_tls_tcp(cfg, control, telemetry, stream, &self.shared)
            } else {
                run_connected(cfg, control, telemetry, stream, &self.shared)
            };
            control.detach_stream();
            match exit {
                SessionExit::Stopped => Ok(()),
                SessionExit::Fatal(e) => {
                    telemetry.set_error(&e);
                    Err(e)
                }
                SessionExit::Retry(msg) => {
                    clear_work(&self.shared.state, &self.shared.found);
                    control.notify_work();
                    Err(msg)
                }
            }
        })();

        if control.user_stopped() {
            Ok(())
        } else {
            control.disarm();
            finish_outcome(outcome, telemetry, &self.shared.fatal)
        }
    }

    /// Stop search workers and release the GPU context / DAG.
    pub fn shutdown(mut self, control: &SessionControl, telemetry: &Telemetry) {
        control.unwind();
        join_workers(self.workers);
        self.verify_tx.take();
        if let Some(verifier) = self.verifier.take() {
            let _ = verifier.join();
        }
        {
            let mut g = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            g.gpu_overflow_logged = None;
        }
        report_gpu_overflow(&self.shared.state, telemetry);
        if control.user_stopped() {
            telemetry.mark_idle();
        }
    }
}

/// Run one mining session until the user stops it or a fatal error occurs.
///
/// A dropped connection is returned to the caller, which retries. Stop shuts the socket
/// down so a blocked read returns at once.
/// Workers re-read the share target and the current job between chunks. Hits from a previous
/// job, or hits that miss the difficulty now in effect, are not submitted.
pub fn run_session(
    cfg: MinerConfig,
    control: SessionControl,
    telemetry: Telemetry,
) -> Result<(), String> {
    let runtime = SessionRuntime::start(&cfg, &control, &telemetry)?;
    let outcome = runtime.run_connection(&cfg, &control, &telemetry);
    let user_stopped = control.user_stopped();
    runtime.shutdown(&control, &telemetry);
    if user_stopped {
        telemetry.mark_idle();
        Ok(())
    } else {
        control.disarm();
        outcome
    }
}

fn finish_outcome(
    outcome: Result<(), String>,
    telemetry: &Telemetry,
    fatal: &Mutex<Option<String>>,
) -> Result<(), String> {
    if let Err(e) = outcome {
        // Retryable disconnects stay out of `error` so the UI can reconnect.
        // Fatal paths already called `set_error`.
        Err(e)
    } else if let Some(e) = take_fatal(fatal) {
        telemetry.set_error(&e);
        Err(e)
    } else {
        telemetry.mark_idle();
        Ok(())
    }
}

enum SessionExit {
    Stopped,
    Retry(String),
    Fatal(String),
}

struct Hit {
    job: JobNotify,
    cand: Candidate,
}

/// Raw GPU hit plus the job it was hashed for. The verifier fills in mix/value.
struct VerifyJob {
    job: JobNotify,
    hit: RawGpuHit,
}

struct JobState {
    difficulty: u64,
    job: Option<JobNotify>,
    accepted: u64,
    rejected: u64,
    stale: u64,
    next_id: u64,
    pending: Vec<u64>,
    submitted: HashSet<(String, u64)>,
    gpu_overflow: bbc_miner_gpu::layout::SearchOverflow,
    gpu_overflow_total: bbc_miner_gpu::layout::SearchOverflow,
    gpu_overflow_logged: Option<Instant>,
}

impl JobState {
    fn new() -> Self {
        Self {
            difficulty: 1,
            job: None,
            accepted: 0,
            rejected: 0,
            stale: 0,
            next_id: 3,
            pending: Vec::new(),
            submitted: HashSet::new(),
            gpu_overflow: Default::default(),
            gpu_overflow_total: Default::default(),
            gpu_overflow_logged: None,
        }
    }
}

struct Shared {
    state: Arc<Mutex<JobState>>,
    hashes: Arc<AtomicU64>,
    found: Arc<Mutex<Vec<Hit>>>,
    fatal: Arc<Mutex<Option<String>>>,
    started: Instant,
}

fn take_fatal(fatal: &Mutex<Option<String>>) -> Option<String> {
    fatal.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn io_stopped(control: &SessionControl, err: &str) -> bool {
    control.user_stopped() || err == "stopped" || control.stopped()
}

fn connect_pool(pool: &str, control: &SessionControl) -> Result<TcpStream, String> {
    if control.stopped() {
        return Err("stopped".into());
    }
    let (host, port) = pool_endpoint(pool)?;
    let addrs = lookup_addrs(&host, port, control)?;
    if control.stopped() {
        return Err("stopped".into());
    }
    let mut last = "connect failed".to_string();
    for addr in &addrs {
        if control.stopped() {
            return Err("stopped".into());
        }
        match TcpStream::connect_timeout(addr, CONNECT_ATTEMPT) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                if control.stopped() {
                    return Err("stopped".into());
                }
                last = e.to_string();
            }
        }
    }
    Err(format!("connect pool: {last}"))
}

fn lookup_addrs(
    host: &str,
    port: u16,
    control: &SessionControl,
) -> Result<Vec<SocketAddr>, String> {
    let host = host.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("bbc-pool-dns".into())
        .spawn(move || {
            let res = (host.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<_>>());
            let _ = tx.send(res);
        })
        .map_err(|e| e.to_string())?;
    loop {
        if control.stopped() {
            return Err("stopped".into());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(v)) if v.is_empty() => return Err("pool host did not resolve".into()),
            Ok(Ok(v)) => return Ok(v),
            Ok(Err(e)) => return Err(format!("dns: {e}")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("dns lookup failed".into());
            }
        }
    }
}

fn prepare_stream(stream: &TcpStream, control: &SessionControl) -> Result<(), String> {
    stream
        .set_read_timeout(Some(READ_SLICE))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    control.attach_stream(stream)
}

fn clear_work(state: &Mutex<JobState>, found: &Mutex<Vec<Hit>>) {
    {
        let mut g = state.lock().unwrap_or_else(PoisonError::into_inner);
        g.job = None;
        g.pending.clear();
        g.submitted.clear();
    }
    found.lock().unwrap_or_else(PoisonError::into_inner).clear();
}

fn run_tls_tcp(
    cfg: &MinerConfig,
    control: &SessionControl,
    telemetry: &Telemetry,
    stream: TcpStream,
    shared: &Shared,
) -> SessionExit {
    let tls_cfg = match client_config(cfg.tls_ca.as_deref()) {
        Ok(cfg) => cfg,
        Err(e) => return SessionExit::Fatal(e),
    };
    let host = pool_host(&cfg.pool);
    let name = match rustls::pki_types::ServerName::try_from(host) {
        Ok(name) => name.to_owned(),
        Err(e) => return SessionExit::Fatal(format!("tls name: {e}")),
    };
    let conn = match rustls::ClientConnection::new(tls_cfg, name) {
        Ok(conn) => conn,
        Err(e) => return SessionExit::Fatal(e.to_string()),
    };
    let tls = rustls::StreamOwned::new(conn, stream);
    run_connected(cfg, control, telemetry, tls, shared)
}

fn run_connected<S: Read + Write>(
    cfg: &MinerConfig,
    control: &SessionControl,
    telemetry: &Telemetry,
    stream: S,
    shared: &Shared,
) -> SessionExit {
    let mut writer = stream;
    let user = format!("{}.{}", cfg.address, cfg.worker);
    if let Err(e) = write_req(
        &mut writer,
        1,
        "mining.subscribe",
        vec![json!("bbc-pool-miner/0.1")],
    ) {
        return io_to_exit(control, &shared.fatal, e);
    }
    let mut reader_buf = Vec::new();
    let subscribed = match read_line(&mut writer, &mut reader_buf, control) {
        Ok(line) => line,
        Err(e) => return io_to_exit(control, &shared.fatal, e),
    };
    note_pool_info(&subscribed, telemetry);
    if let Err(e) = write_req(
        &mut writer,
        2,
        "mining.authorize",
        vec![json!(user.clone()), json!("x")],
    ) {
        return io_to_exit(control, &shared.fatal, e);
    }
    let auth = match read_line(&mut writer, &mut reader_buf, control) {
        Ok(line) => line,
        Err(e) => return io_to_exit(control, &shared.fatal, e),
    };
    if !authorize_ok(&auth) {
        return SessionExit::Fatal("pool rejected authorization".into());
    }
    telemetry.set_state("mining", "Authorized. Waiting for a job…");
    telemetry.log("ok", "status", "Authorized with the pool.");

    let mut last_hash_report = Instant::now();
    let mut last_hashes = 0u64;
    while !control.stopped() {
        if let Some(e) = take_fatal(&shared.fatal) {
            if control.user_stopped() {
                return SessionExit::Stopped;
            }
            return SessionExit::Fatal(e);
        }
        // Every line already buffered (set_difficulty, notify, submit results) is applied
        // before the next mining.submit. One read per pass left diff-1 GPU hits queued
        // while vardiff had already moved on.
        loop {
            match read_line_opt(&mut writer, &mut reader_buf) {
                Ok(Some(line)) => {
                    if let Err(e) =
                        handle_line(&line, &shared.state, &shared.found, telemetry, control)
                    {
                        return io_to_exit(control, &shared.fatal, e);
                    }
                }
                Ok(None) => break,
                Err(e) => return io_to_exit(control, &shared.fatal, e),
            }
        }

        let batch = submittable(&shared.state, &shared.found);
        for hit in batch {
            if !nonce::contains(
                nonce::NonceRange {
                    prefix: nonce::prefix_of(hit.job.nonce_start),
                    start: hit.job.nonce_start,
                    count: hit.job.nonce_count,
                },
                hit.cand.nonce,
            ) {
                continue;
            }
            let key = (hit.job.job_id.clone(), hit.cand.nonce);
            let id = {
                let mut g = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(current) = g.job.clone() else {
                    continue;
                };
                if !admit_hit(&hit.job, hit.cand.value, &current, g.difficulty) {
                    continue;
                }
                if !g.submitted.insert(key) {
                    continue;
                }
                let id = g.next_id;
                g.next_id = g.next_id.saturating_add(1);
                g.pending.push(id);
                id
            };
            let mix = hex::encode(hit.cand.mix.0);
            if let Err(e) = write_req(
                &mut writer,
                id,
                "mining.submit",
                vec![
                    json!(user.clone()),
                    json!(hit.job.job_id),
                    json!(hit.cand.nonce.to_string()),
                    json!(mix),
                ],
            ) {
                return io_to_exit(control, &shared.fatal, e);
            }
            telemetry.log(
                "info",
                "share",
                &format!("Submitted share nonce={}", hit.cand.nonce),
            );
            if let Some(net) = parse_target_hex(&hit.job.target)
                && hash_meets_target(hit.cand.value, net)
            {
                telemetry.log(
                    "ok",
                    "share",
                    &format!("Found a network-target candidate nonce={}", hit.cand.nonce),
                );
            }
        }

        report_gpu_overflow(&shared.state, telemetry);

        if last_hash_report.elapsed() >= Duration::from_secs(1) {
            let total = shared.hashes.load(Ordering::Relaxed);
            let delta = total.saturating_sub(last_hashes);
            last_hashes = total;
            let secs = last_hash_report.elapsed().as_secs_f64().max(0.001);
            last_hash_report = Instant::now();
            let rate = delta as f64 / secs;
            let (diff, job, acc, rej, stale) = {
                let g = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                (g.difficulty, g.job.clone(), g.accepted, g.rejected, g.stale)
            };
            telemetry.with(|l| {
                l.snap.gpu_usage = control.gpu_usage();
                l.snap.cpu_usage = control.cpu_usage();
                l.snap.paused = control.paused();
                l.snap.difficulty = diff;
                l.snap.accepted = acc;
                l.snap.rejected = rej;
                l.snap.stale = stale;
                l.snap.uptime_secs = shared.started.elapsed().as_secs();
                if control.paused() {
                    l.snap.hashrate = 0.0;
                    l.snap.state = "paused".into();
                    l.snap.status = format!(
                        "Paused · {} usage {}%",
                        if cfg.backend == "cpu" { "CPU" } else { "GPU" },
                        if cfg.backend == "cpu" {
                            control.cpu_usage()
                        } else {
                            control.gpu_usage()
                        }
                    );
                } else {
                    l.snap.hashrate = rate;
                    if let Some(j) = job {
                        l.snap.height = Some(j.height);
                        l.snap.job_id = Some(j.job_id);
                        let usage = if cfg.backend == "cpu" {
                            control.cpu_usage()
                        } else {
                            control.gpu_usage()
                        };
                        l.snap.status = format!(
                            "Mining · block {} · {} {}%",
                            l.snap.height.unwrap_or(0),
                            if cfg.backend == "cpu" { "CPU" } else { "GPU" },
                            usage
                        );
                        l.snap.state = "mining".into();
                    }
                }
            });
        }
    }
    if let Some(e) = take_fatal(&shared.fatal)
        && !control.user_stopped()
    {
        return SessionExit::Fatal(e);
    }
    SessionExit::Stopped
}

/// Log GPU result overflow, at most once every ten seconds.
fn report_gpu_overflow(state: &Mutex<JobState>, telemetry: &Telemetry) {
    let message = {
        let mut g = state.lock().unwrap_or_else(PoisonError::into_inner);
        if g.gpu_overflow.is_empty()
            || g.gpu_overflow_logged
                .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            return;
        }
        let now = std::mem::take(&mut g.gpu_overflow);
        let total = g.gpu_overflow_total;
        g.gpu_overflow_logged = Some(Instant::now());
        format!(
            "GPU result overflow: dropped {} candidate(s), skipped {} nonce(s). Session total: {} dropped, {} skipped. This can happen while share difficulty is very low.",
            now.dropped, now.skipped_nonces, total.dropped, total.skipped_nonces
        )
    };
    telemetry.log("warn", "share", &message);
}

fn io_to_exit(control: &SessionControl, fatal: &Mutex<Option<String>>, err: String) -> SessionExit {
    if control.user_stopped() || err == "stopped" {
        return SessionExit::Stopped;
    }
    if let Some(e) = take_fatal(fatal) {
        return SessionExit::Fatal(e);
    }
    if control.stopped() {
        return SessionExit::Stopped;
    }
    SessionExit::Retry(err)
}

/// Easier of the share target and the network target. The device searches this bound.
fn search_target(difficulty: u64, net: bbc_types::U256) -> bbc_types::U256 {
    let share = share_target(difficulty.max(1)).0;
    if share > net { share } else { net }
}

/// Keep a hit only when it still belongs to the current job and meets the live target.
fn admit_hit(
    hit_job: &JobNotify,
    value: bbc_types::U256,
    current: &JobNotify,
    difficulty: u64,
) -> bool {
    if hit_job.job_id != current.job_id {
        return false;
    }
    let Some(net) = parse_target_hex(&current.target) else {
        return false;
    };
    value <= search_target(difficulty, net)
}

fn submittable(state: &Mutex<JobState>, found: &Mutex<Vec<Hit>>) -> Vec<Hit> {
    let (job, difficulty) = {
        let g = state.lock().unwrap_or_else(PoisonError::into_inner);
        (g.job.clone(), g.difficulty)
    };
    let Some(current) = job else {
        found.lock().unwrap_or_else(PoisonError::into_inner).clear();
        return Vec::new();
    };
    let mut q = found.lock().unwrap_or_else(PoisonError::into_inner);
    q.retain(|hit| admit_hit(&hit.job, hit.cand.value, &current, difficulty));
    let n = SUBMIT_BATCH.min(q.len());
    q.drain(..n).collect()
}

fn join_workers(workers: Vec<std::thread::JoinHandle<()>>) {
    for w in workers {
        let _ = w.join();
    }
}

fn spawn_share_verifier(
    rx: mpsc::Receiver<VerifyJob>,
    state: Arc<Mutex<JobState>>,
    found: Arc<Mutex<Vec<Hit>>>,
    control: SessionControl,
    fatal: Arc<Mutex<Option<String>>>,
) -> Result<JoinHandle<()>, String> {
    let algo = mainnet_verifier()?;
    std::thread::Builder::new()
        .name("bbc-share-verify".into())
        .spawn(move || share_verifier_loop(algo, rx, state, found, control, fatal))
        .map_err(|e| format!("share verifier thread: {e}"))
}

fn share_verifier_loop(
    algo: bbc_pow::ProgPow094,
    rx: mpsc::Receiver<VerifyJob>,
    state: Arc<Mutex<JobState>>,
    found: Arc<Mutex<Vec<Hit>>>,
    control: SessionControl,
    fatal: Arc<Mutex<Option<String>>>,
) {
    while !control.stopped() {
        match rx.recv_timeout(VERIFY_RECV_SLICE) {
            Ok(job) => {
                if control.stopped() {
                    break;
                }
                match verify_gpu_nonce(
                    &algo,
                    &job.hit.preimage,
                    job.hit.height,
                    job.hit.start,
                    job.hit.count,
                    job.hit.nonce,
                    job.hit.target,
                ) {
                    Ok(Some(cand)) => queue_verified_hit(&state, &found, job.job, cand),
                    Ok(None) => {}
                    Err(e) => {
                        let mut slot = fatal.lock().unwrap_or_else(PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        control.unwind();
                        return;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn queue_verified_hit(
    state: &Mutex<JobState>,
    found: &Mutex<Vec<Hit>>,
    job: JobNotify,
    cand: Candidate,
) {
    let (current, difficulty) = {
        let g = state.lock().unwrap_or_else(PoisonError::into_inner);
        (g.job.clone(), g.difficulty)
    };
    let Some(current) = current else {
        return;
    };
    if admit_hit(&job, cand.value, &current, difficulty) {
        found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Hit { job, cand });
    }
}

fn enqueue_verify(tx: &SyncSender<VerifyJob>, job: VerifyJob, control: &SessionControl) -> bool {
    let mut pending = job;
    loop {
        if control.stopped() {
            return false;
        }
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(TrySendError::Full(job)) => {
                pending = job;
                if control.wait_for_stop(Duration::from_millis(1)) {
                    return false;
                }
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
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
    found: Arc<Mutex<Vec<Hit>>>,
    control: SessionControl,
    fatal_on_error: bool,
    fatal: Arc<Mutex<Option<String>>>,
    verify_tx: Option<SyncSender<VerifyJob>>,
) {
    let mut cursor = 0u64;
    let mut last_job = String::new();
    let gpu = fatal_on_error;
    while !control.stopped() {
        if control.paused() {
            if control.wait_interruptible(Duration::from_millis(200)) {
                break;
            }
            continue;
        }
        let (job, difficulty) = {
            let g = state.lock().unwrap_or_else(PoisonError::into_inner);
            (g.job.clone(), g.difficulty)
        };
        let Some(j) = job else {
            if control.wait_interruptible(Duration::from_millis(20)) {
                break;
            }
            continue;
        };
        if j.job_id != last_job {
            last_job = j.job_id.clone();
            cursor = 0;
            found.lock().unwrap_or_else(PoisonError::into_inner).clear();
        }
        let Ok(pre) = parse_hash(&j.pow_preimage) else {
            if control.wait_for_stop(Duration::from_millis(50)) {
                break;
            }
            continue;
        };
        let Some(net) = parse_target_hex(&j.target) else {
            if control.wait_for_stop(Duration::from_millis(50)) {
                break;
            }
            continue;
        };
        let target = search_target(difficulty, net);
        let slice = thread_slice(j.nonce_start, j.nonce_count, index, threads);
        if slice.1 == 0 {
            if control.wait_for_stop(Duration::from_millis(20)) {
                break;
            }
            continue;
        }
        if cursor < slice.0 || cursor >= slice.0.saturating_add(slice.1) {
            cursor = slice.0;
        }
        let remain = slice.0.saturating_add(slice.1).saturating_sub(cursor);
        let usage = if gpu {
            control.gpu_usage()
        } else {
            control.cpu_usage()
        };
        let live_batch = if gpu {
            scaled_gpu_batch(batch, usage)
        } else {
            scaled_cpu_batch(batch, usage)
        };
        let n = live_batch.min(remain).max(1);
        let mut left = n;
        let mut at = cursor;
        let work_started = Instant::now();
        while left > 0 && !control.stopped() && !control.paused() {
            let (job_now, diff_now) = {
                let g = state.lock().unwrap_or_else(PoisonError::into_inner);
                (g.job.clone(), g.difficulty)
            };
            if job_now.as_ref().map(|cur| cur.job_id.as_str()) != Some(j.job_id.as_str())
                || diff_now != difficulty
            {
                break;
            }
            let step = if gpu { GPU_CHECK_CHUNK.min(left) } else { left };
            let search_start = at;
            let result = backend.search(&pre, j.height, at, step, target, control.stop_flag());
            if gpu {
                let overflow = backend.take_overflow();
                if !overflow.is_empty() {
                    let mut g = state.lock().unwrap_or_else(PoisonError::into_inner);
                    g.gpu_overflow.add(overflow);
                    g.gpu_overflow_total.add(overflow);
                }
            }
            match result {
                Ok(cands) => {
                    hashes.fetch_add(step, Ordering::Relaxed);
                    at = at.wrapping_add(step);
                    left = left.saturating_sub(step);
                    cursor = at;
                    let (job_after, diff_after) = {
                        let g = state.lock().unwrap_or_else(PoisonError::into_inner);
                        (g.job.clone(), g.difficulty)
                    };
                    let Some(current) = job_after else {
                        continue;
                    };
                    if current.job_id != j.job_id {
                        continue;
                    }
                    if !backend.search_is_verified() {
                        let Some(tx) = verify_tx.as_ref() else {
                            continue;
                        };
                        for cand in cands {
                            let queued = enqueue_verify(
                                tx,
                                VerifyJob {
                                    job: j.clone(),
                                    hit: RawGpuHit {
                                        preimage: pre,
                                        height: j.height,
                                        start: search_start,
                                        count: step,
                                        target,
                                        nonce: cand.nonce,
                                    },
                                },
                                &control,
                            );
                            if !queued {
                                break;
                            }
                        }
                        continue;
                    }
                    let fresh: Vec<Candidate> = cands
                        .into_iter()
                        .filter(|c| admit_hit(&j, c.value, &current, diff_after))
                        .collect();
                    if !fresh.is_empty() {
                        let mut q = found.lock().unwrap_or_else(PoisonError::into_inner);
                        for cand in fresh {
                            q.push(Hit {
                                job: j.clone(),
                                cand,
                            });
                        }
                    }
                }
                Err(e) => {
                    if fatal_on_error {
                        let mut slot = fatal.lock().unwrap_or_else(PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        control.unwind();
                        return;
                    }
                    if control.wait_for_stop(Duration::from_millis(50)) {
                        return;
                    }
                    break;
                }
            }
        }
        if usage < 100 && !control.stopped() && !control.paused() {
            let idle = idle_after_work(work_started.elapsed(), usage);
            if !idle.is_zero() && control.wait_interruptible(idle) {
                break;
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

fn note_pool_info(line: &str, telemetry: &Telemetry) {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Some(info) = v
        .get("result")
        .and_then(Value::as_array)
        .and_then(|a| a.get(3))
    else {
        return;
    };
    let bps = info
        .get("pool_fee_bps")
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok());
    let percent = info
        .get("pool_fee_percent")
        .and_then(Value::as_str)
        .map(str::to_string);
    if bps.is_none() && percent.is_none() {
        return;
    }
    telemetry.with(|l| {
        l.snap.pool_fee_bps = bps;
        l.snap.pool_fee_percent = percent.clone();
    });
    if let Some(p) = percent {
        telemetry.log("info", "status", &format!("Pool fee {p}%"));
    } else if let Some(b) = bps {
        telemetry.log("info", "status", &format!("Pool fee {b} bps"));
    }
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
    found: &Arc<Mutex<Vec<Hit>>>,
    telemetry: &Telemetry,
    control: &SessionControl,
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
                    let mut g = state.lock().unwrap_or_else(PoisonError::into_inner);
                    let changed =
                        g.job.as_ref().map(|j| j.job_id.as_str()) != Some(n.job_id.as_str());
                    g.job = Some(n);
                    if changed {
                        g.submitted.clear();
                        drop(g);
                        found.lock().unwrap_or_else(PoisonError::into_inner).clear();
                        control.notify_work();
                    }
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
                    let mut g = state.lock().unwrap_or_else(PoisonError::into_inner);
                    g.difficulty = d;
                    drop(g);
                    control.notify_work();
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

fn is_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
    )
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
            Ok(0) => {
                if control.stopped() {
                    return Err("stopped".into());
                }
                return Err("pool closed the connection".into());
            }
            Ok(n) => {
                scratch.extend_from_slice(&tmp[..n]);
                if scratch.len() > 1024 * 1024 {
                    return Err("stratum line too long".into());
                }
            }
            Err(e) if is_timeout(&e) => {}
            Err(e) => {
                if control.stopped() {
                    return Err("stopped".into());
                }
                return Err(e.to_string());
            }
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
        Err(e) if is_timeout(&e) => Ok(None),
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
    use bbc_pow::PowAlgorithm;

    #[test]
    fn validates_pool_worker_and_address() {
        assert!(validate_pool_addr(DEFAULT_POOL).is_ok());
        assert!(validate_pool_addr("127.0.0.1:3333").is_ok());
        assert!(validate_pool_addr(DEFAULT_CPU_POOL).is_ok());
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

    fn payout() -> String {
        encode_mainnet(&Address([0x42; 32]))
    }

    fn cfg_for(pool: &str) -> MinerConfig {
        MinerConfig {
            pool: pool.into(),
            address: payout(),
            worker: "rig1".into(),
            backend: "cpu".into(),
            threads: 1,
            device: 0,
            tls: false,
            tls_ca: None,
            batch: 1,
            gpu_usage: 100,
            cpu_usage: 100,
        }
    }

    fn job(id: &str) -> JobNotify {
        let net = bbc_pool_protocol::difficulty::target_hex(share_target(1 << 48).0);
        JobNotify {
            job_id: id.into(),
            template: "aa".repeat(32),
            pow_preimage: "bb".repeat(32),
            height: 1,
            target: net,
            nonce_start: 0,
            nonce_count: 1_000,
            clean_jobs: true,
        }
    }

    /// Hash that meets difficulty 1 and misses difficulty 2.
    fn easy_only() -> bbc_types::U256 {
        share_target(2)
            .0
            .saturating_add(bbc_types::U256::from(1u64))
    }

    #[test]
    fn gpu_check_chunk_matches_solo_efficiency() {
        assert_eq!(GPU_CHECK_CHUNK, 4_194_304);
        assert_eq!(GPU_STEP, 4_194_304);
        assert_eq!(crate::backend::gpu_stop_chunk(), 4_194_304);
        const {
            assert!(GPU_STEP >= GPU_CHECK_CHUNK);
        }
    }

    #[test]
    fn difficulty_raise_and_new_job_drop_stale_hits() {
        let current = job("1");
        let easy = easy_only();
        assert!(easy <= search_target(1, parse_target_hex(&current.target).unwrap()));
        assert!(easy > search_target(2, parse_target_hex(&current.target).unwrap()));
        assert!(admit_hit(&current, easy, &current, 1));
        assert!(
            !admit_hit(&current, easy, &current, 2),
            "a diff-1 hit must be dropped when the pool raises difficulty"
        );
        let next = job("2");
        assert!(
            !admit_hit(&current, easy, &next, 1),
            "a hit from the previous job must be dropped"
        );
    }

    struct GateBackend {
        entered: Arc<AtomicBool>,
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
        hits: Vec<Candidate>,
        calls: u32,
    }

    impl MineBackend for GateBackend {
        fn search(
            &mut self,
            _preimage: &bbc_crypto::Hash32,
            _height: u64,
            _start: u64,
            _count: u64,
            _target: bbc_types::U256,
            stop: &AtomicBool,
        ) -> Result<Vec<Candidate>, String> {
            self.calls = self.calls.saturating_add(1);
            // Only the search that is already in flight overlaps the change.
            // A later search is new work and must not replay that hit.
            if self.calls > 1 {
                return Ok(Vec::new());
            }
            self.entered.store(true, Ordering::SeqCst);
            let (lock, cv) = &*self.release;
            let mut guard = lock.lock().unwrap();
            while !*guard && !stop.load(Ordering::SeqCst) {
                let (next, _) = cv.wait_timeout(guard, Duration::from_millis(20)).unwrap();
                guard = next;
            }
            Ok(self.hits.clone())
        }

        fn name(&self) -> &'static str {
            "cpu"
        }
    }

    fn wait_flag(flag: &AtomicBool) {
        let start = Instant::now();
        while !flag.load(Ordering::SeqCst) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "worker never entered search"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run_gate(mutate: impl FnOnce(&Mutex<JobState>) + Send + 'static) {
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let easy = easy_only();
        let backend = GateBackend {
            entered: entered.clone(),
            release: release.clone(),
            calls: 0,
            hits: vec![Candidate {
                nonce: 7,
                mix: bbc_crypto::Hash32([0; 32]),
                value: easy,
            }],
        };
        let state = Arc::new(Mutex::new(JobState {
            job: Some(job("1")),
            ..JobState::new()
        }));
        let found = Arc::new(Mutex::new(Vec::new()));
        let control = SessionControl::new();
        let state_worker = state.clone();
        let found_worker = found.clone();
        let control_worker = control.clone();
        let worker = std::thread::spawn(move || {
            worker_loop(
                Box::new(backend),
                0,
                1,
                1,
                state_worker,
                Arc::new(AtomicU64::new(0)),
                found_worker,
                control_worker,
                false,
                Arc::new(Mutex::new(None)),
                None,
            );
        });
        wait_flag(&entered);
        mutate(&state);
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        std::thread::sleep(Duration::from_millis(50));
        control.stop();
        worker.join().unwrap();
        let queued = found.lock().unwrap();
        assert!(
            queued.is_empty(),
            "stale or low-difficulty hit was queued: {}",
            queued.len()
        );
    }

    #[test]
    fn worker_drops_inflight_hit_when_difficulty_rises() {
        run_gate(|state| {
            state.lock().unwrap().difficulty = 1_000_000;
        });
    }

    #[test]
    fn worker_drops_inflight_hit_when_job_changes() {
        run_gate(|state| {
            let mut g = state.lock().unwrap();
            g.job = Some(job("2"));
            g.submitted.clear();
        });
    }

    #[test]
    fn stop_wakes_backoff_wait_immediately() {
        let control = SessionControl::new();
        let waiter = control.clone();
        let started = Arc::new(AtomicBool::new(false));
        let flag = started.clone();
        let handle = std::thread::spawn(move || {
            flag.store(true, Ordering::SeqCst);
            waiter.wait_for_stop(Duration::from_secs(30))
        });
        wait_flag(&started);
        std::thread::sleep(Duration::from_millis(20));
        let t0 = Instant::now();
        control.stop();
        assert!(handle.join().unwrap());
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "backoff wait took {:?}",
            t0.elapsed()
        );
    }

    fn silent_pool(listener: std::net::TcpListener, done: &AtomicBool) {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            if done.load(Ordering::SeqCst) || Instant::now() > deadline {
                return;
            }
            match listener.accept() {
                Ok((sock, _)) => break sock,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        };
        stream.set_nonblocking(false).unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(b"{}\n");
        let _ = stream.flush();
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(b"{\"id\":2,\"result\":true,\"error\":null}\n");
        let _ = stream.flush();
        let end = Instant::now() + Duration::from_secs(5);
        while !done.load(Ordering::SeqCst) && Instant::now() < end {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    #[test]
    fn stop_unblocks_stratum_read_and_returns_to_idle() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = done.clone();
        let server = std::thread::spawn(move || silent_pool(listener, &done_srv));
        let cfg = cfg_for(&addr.to_string());
        let control = SessionControl::new();
        let tel = Telemetry::new(&cfg);
        let (tx, rx) = std::sync::mpsc::channel();
        let c2 = control.clone();
        let t2 = tel.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run_session(cfg, c2, t2));
        });
        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.state == "mining" || start.elapsed() > Duration::from_secs(3) {
                assert_eq!(snap.state, "mining", "{}", snap.status);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        let t0 = Instant::now();
        control.stop();
        let result = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop did not unblock the stratum read");
        assert!(result.is_ok(), "{result:?}");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            t0.elapsed()
        );
        assert_eq!(tel.snapshot().state, "idle");
        done.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    #[test]
    fn refused_connect_returns_so_the_caller_can_back_off() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let cfg = cfg_for(&addr.to_string());
        let control = SessionControl::new();
        let tel = Telemetry::new(&cfg);
        let t0 = Instant::now();
        let err = run_session(cfg, control, tel.clone()).unwrap_err();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "connect failure slept {:?}",
            t0.elapsed()
        );
        assert!(!err.is_empty());
        assert_ne!(tel.snapshot().state, "error");
    }

    #[test]
    fn difficulty_message_drops_queued_hits_before_submit() {
        let cfg = cfg_for("127.0.0.1:1");
        let tel = Telemetry::new(&cfg);
        let state = Arc::new(Mutex::new(JobState {
            job: Some(job("1")),
            ..JobState::new()
        }));
        let found = Arc::new(Mutex::new(vec![Hit {
            job: job("1"),
            cand: Candidate {
                nonce: 7,
                mix: bbc_crypto::Hash32([0; 32]),
                value: easy_only(),
            },
        }]));
        // Both lines are already in the socket buffer. They must be applied before submit.
        let control = SessionControl::new();
        handle_line(
            r#"{"id":null,"method":"mining.set_difficulty","params":[16]}"#,
            &state,
            &found,
            &tel,
            &control,
        )
        .unwrap();
        let kept = submittable(&state, &found);
        assert!(
            kept.is_empty(),
            "diff-1 hit survived a difficulty raise to {}",
            state.lock().unwrap().difficulty
        );
        found.lock().unwrap().push(Hit {
            job: job("1"),
            cand: Candidate {
                nonce: 8,
                mix: bbc_crypto::Hash32([1; 32]),
                value: easy_only(),
            },
        });
        let new_job = job("2");
        let params = serde_json::to_string(&new_job.to_params()).unwrap();
        let line = format!(r#"{{"id":null,"method":"mining.notify","params":{params}}}"#);
        handle_line(&line, &state, &found, &tel, &control).unwrap();
        assert!(found.lock().unwrap().is_empty(), "stale job hit was kept");
        assert_eq!(
            state
                .lock()
                .unwrap()
                .job
                .as_ref()
                .map(|j| j.job_id.as_str()),
            Some("2")
        );
    }

    #[test]
    fn stop_interrupts_blocked_tcp_connect() {
        let cfg = cfg_for("192.0.2.1:81");
        let control = SessionControl::new();
        let tel = Telemetry::new(&cfg);
        let (tx, rx) = std::sync::mpsc::channel();
        let c2 = control.clone();
        let t2 = tel.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run_session(cfg, c2, t2));
        });
        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.state == "connecting" || start.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(30));
        let t0 = Instant::now();
        control.stop();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("stop did not interrupt connect")
            .expect("connect was not interrupted");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "connect stop took {:?}",
            t0.elapsed()
        );
        assert_eq!(tel.snapshot().state, "idle");
    }

    fn silent_pool_n(listener: std::net::TcpListener, done: &AtomicBool, sessions: u32) {
        listener.set_nonblocking(true).unwrap();
        let mut served = 0u32;
        while served < sessions && !done.load(Ordering::SeqCst) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                if done.load(Ordering::SeqCst) || Instant::now() > deadline {
                    return;
                }
                match listener.accept() {
                    Ok((sock, _)) => break sock,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"{}\n");
            let _ = stream.flush();
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"{\"id\":2,\"result\":true,\"error\":null}\n");
            let _ = stream.flush();
            served = served.saturating_add(1);
            if served < sessions {
                // Drop the first connection so the runtime has to reconnect.
                drop(stream);
                continue;
            }
            let end = Instant::now() + Duration::from_secs(5);
            while !done.load(Ordering::SeqCst) && Instant::now() < end {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    }

    #[test]
    fn runtime_keeps_workers_across_reconnect_and_stop_returns_idle() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = done.clone();
        let server = std::thread::spawn(move || silent_pool_n(listener, &done_srv, 2));
        let cfg = cfg_for(&addr.to_string());
        let control = SessionControl::new();
        let tel = Telemetry::new(&cfg);
        let runtime = SessionRuntime::start(&cfg, &control, &tel).unwrap();
        let first = runtime.run_connection(&cfg, &control, &tel);
        assert!(
            first.is_err(),
            "first pool drop should be retryable: {first:?}"
        );
        assert!(!control.user_stopped());
        let (tx, rx) = std::sync::mpsc::channel();
        let c2 = control.clone();
        let t2 = tel.clone();
        let cfg2 = cfg.clone();
        std::thread::spawn(move || {
            let result = runtime.run_connection(&cfg2, &c2, &t2);
            runtime.shutdown(&c2, &t2);
            let _ = tx.send(result);
        });
        let wait = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.state == "mining" || wait.elapsed() > Duration::from_secs(3) {
                assert_eq!(snap.state, "mining", "{}", snap.status);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        control.stop();
        let result = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop did not unblock the second session");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(tel.snapshot().state, "idle");
        done.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    fn easy_job(id: &str) -> JobNotify {
        let mut j = job(id);
        j.target = bbc_pool_protocol::difficulty::target_hex(bbc_types::U256::MAX);
        j.nonce_count = 10_000;
        j
    }

    struct RawHitBackend {
        entered: Arc<AtomicBool>,
        search_thread: Arc<Mutex<Option<std::thread::ThreadId>>>,
        searches: Arc<AtomicU64>,
        nonce: u64,
        last_count: Arc<AtomicU64>,
        block_until_stop: bool,
    }

    impl MineBackend for RawHitBackend {
        fn search(
            &mut self,
            _preimage: &bbc_crypto::Hash32,
            _height: u64,
            start: u64,
            count: u64,
            _target: bbc_types::U256,
            stop: &AtomicBool,
        ) -> Result<Vec<Candidate>, String> {
            self.searches.fetch_add(1, Ordering::SeqCst);
            self.last_count.store(count, Ordering::SeqCst);
            *self.search_thread.lock().unwrap() = Some(std::thread::current().id());
            self.entered.store(true, Ordering::SeqCst);
            if self.block_until_stop {
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Ok(Vec::new());
            }
            if nonce_in_search(start, count, self.nonce) {
                Ok(vec![Candidate {
                    nonce: self.nonce,
                    mix: bbc_crypto::Hash32([0; 32]),
                    value: bbc_types::U256::ZERO,
                }])
            } else {
                Ok(Vec::new())
            }
        }

        fn name(&self) -> &'static str {
            "opencl"
        }

        fn search_is_verified(&self) -> bool {
            false
        }
    }

    fn nonce_in_search(start: u64, count: u64, nonce: u64) -> bool {
        crate::backend::nonce_in_range(start, count, nonce)
    }

    fn wait_found(found: &Mutex<Vec<Hit>>, want: usize) {
        let start = Instant::now();
        while found.lock().unwrap().len() < want {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "verifier never queued a share"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn gpu_hits_are_verified_off_the_search_thread() {
        let entered = Arc::new(AtomicBool::new(false));
        let search_thread = Arc::new(Mutex::new(None));
        let searches = Arc::new(AtomicU64::new(0));
        let last_count = Arc::new(AtomicU64::new(0));
        let backend = RawHitBackend {
            entered: entered.clone(),
            search_thread: search_thread.clone(),
            searches: searches.clone(),
            nonce: 0,
            last_count: last_count.clone(),
            block_until_stop: false,
        };
        let state = Arc::new(Mutex::new(JobState {
            job: Some(easy_job("1")),
            difficulty: 1,
            ..JobState::new()
        }));
        let found = Arc::new(Mutex::new(Vec::new()));
        let control = SessionControl::new();
        let fatal = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::sync_channel(GPU_VERIFY_QUEUE);
        let verifier = spawn_share_verifier(
            rx,
            state.clone(),
            found.clone(),
            control.clone(),
            fatal.clone(),
        )
        .unwrap();
        let worker = std::thread::spawn({
            let state = state.clone();
            let found = found.clone();
            let control = control.clone();
            let fatal = fatal.clone();
            move || {
                worker_loop(
                    Box::new(backend),
                    0,
                    1,
                    GPU_STEP,
                    state,
                    Arc::new(AtomicU64::new(0)),
                    found,
                    control,
                    true,
                    fatal,
                    Some(tx),
                );
            }
        });
        wait_flag(&entered);
        let overlap_deadline = Instant::now() + Duration::from_secs(2);
        let mut overlapped = false;
        while Instant::now() < overlap_deadline {
            if searches.load(Ordering::SeqCst) >= 2 && found.lock().unwrap().is_empty() {
                overlapped = true;
                break;
            }
            if !found.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        wait_found(&found, 1);
        let queued = found.lock().unwrap();
        assert_eq!(queued[0].cand.nonce, 0);
        assert_ne!(queued[0].cand.mix, bbc_crypto::Hash32([0; 32]));
        drop(queued);
        let search_id = search_thread.lock().unwrap().expect("search thread");
        assert_ne!(
            search_id,
            verifier.thread().id(),
            "CPU ProgPoW verification ran on the GPU search thread"
        );
        assert!(
            overlapped || searches.load(Ordering::SeqCst) >= 2,
            "GPU thread stalled until verification finished"
        );
        assert!(
            last_count.load(Ordering::SeqCst) <= GPU_CHECK_CHUNK,
            "GPU search range exceeded the stop-check chunk"
        );
        control.stop();
        worker.join().unwrap();
        drop(verifier);
        assert!(fatal.lock().unwrap().is_none());
    }

    #[test]
    fn verifier_drops_invalid_stale_and_low_diff_hits() {
        let algo = mainnet_verifier().unwrap();
        let current = easy_job("1");
        let pre = parse_hash(&current.pow_preimage).unwrap();
        let hash0 = algo.evaluate(&pre, current.height, 0).unwrap();

        // Invalid: full 256-bit target harder than this hash.
        let hard = hash0.value.saturating_sub(bbc_types::U256::from(1u64));
        assert!(
            verify_gpu_nonce(&algo, &pre, current.height, 0, 16, 0, hard)
                .unwrap()
                .is_none()
        );

        let state = Mutex::new(JobState {
            job: Some(current.clone()),
            difficulty: 1,
            ..JobState::new()
        });
        let found = Mutex::new(Vec::new());
        let cand = verify_gpu_nonce(&algo, &pre, current.height, 0, 16, 0, bbc_types::U256::MAX)
            .unwrap()
            .expect("easy target");
        queue_verified_hit(&state, &found, current.clone(), cand);
        assert_eq!(found.lock().unwrap().len(), 1);

        // Stale job.
        found.lock().unwrap().clear();
        state.lock().unwrap().job = Some(easy_job("2"));
        queue_verified_hit(&state, &found, current.clone(), cand);
        assert!(
            found.lock().unwrap().is_empty(),
            "stale job hit was queued for submit"
        );

        // Low difficulty: raise the live share difficulty above this hash.
        // `job` uses a hard network target, so a difficulty raise actually tightens
        // `search_target`. `easy_job` leaves the network target at MAX, which would
        // keep every hash admissible.
        let tight = job("1");
        state.lock().unwrap().job = Some(tight.clone());
        state.lock().unwrap().difficulty = 1;
        assert!(admit_hit(&tight, cand.value, &tight, 1));
        let mut hard_diff = 2u64;
        while admit_hit(&tight, cand.value, &tight, hard_diff) {
            hard_diff = hard_diff.saturating_mul(2);
            assert!(hard_diff < 1 << 40, "could not find a rejecting difficulty");
        }
        state.lock().unwrap().difficulty = hard_diff;
        queue_verified_hit(&state, &found, tight.clone(), cand);
        assert!(
            found.lock().unwrap().is_empty(),
            "low-difficulty hit was queued for submit"
        );

        // submittable() is the last filter before mining.submit.
        let state = Mutex::new(JobState {
            job: Some(tight.clone()),
            difficulty: hard_diff,
            ..JobState::new()
        });
        let found = Mutex::new(vec![Hit { job: tight, cand }]);
        assert!(submittable(&state, &found).is_empty());
    }

    #[test]
    fn stop_and_job_switch_end_raw_gpu_search_promptly() {
        let entered = Arc::new(AtomicBool::new(false));
        let backend = RawHitBackend {
            entered: entered.clone(),
            search_thread: Arc::new(Mutex::new(None)),
            searches: Arc::new(AtomicU64::new(0)),
            nonce: 0,
            last_count: Arc::new(AtomicU64::new(0)),
            block_until_stop: true,
        };
        let state = Arc::new(Mutex::new(JobState {
            job: Some(easy_job("1")),
            ..JobState::new()
        }));
        let found = Arc::new(Mutex::new(Vec::new()));
        let control = SessionControl::new();
        let fatal = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::sync_channel(GPU_VERIFY_QUEUE);
        let verifier = spawn_share_verifier(
            rx,
            state.clone(),
            found.clone(),
            control.clone(),
            fatal.clone(),
        )
        .unwrap();
        let worker = std::thread::spawn({
            let state = state.clone();
            let found = found.clone();
            let control = control.clone();
            move || {
                worker_loop(
                    Box::new(backend),
                    0,
                    1,
                    GPU_STEP,
                    state,
                    Arc::new(AtomicU64::new(0)),
                    found,
                    control,
                    true,
                    fatal,
                    Some(tx),
                );
            }
        });
        wait_flag(&entered);
        let t0 = Instant::now();
        control.stop();
        worker.join().unwrap();
        drop(verifier);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            t0.elapsed()
        );

        // Job switch: a gated verified backend already covers in-flight hits. Here the
        // worker must leave the old job as soon as search returns.
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let backend = GateBackend {
            entered: entered.clone(),
            release: release.clone(),
            calls: 0,
            hits: vec![Candidate {
                nonce: 7,
                mix: bbc_crypto::Hash32([0; 32]),
                value: easy_only(),
            }],
        };
        let state = Arc::new(Mutex::new(JobState {
            job: Some(job("1")),
            ..JobState::new()
        }));
        let found = Arc::new(Mutex::new(Vec::new()));
        let control = SessionControl::new();
        let worker = std::thread::spawn({
            let state = state.clone();
            let found = found.clone();
            let control = control.clone();
            move || {
                worker_loop(
                    Box::new(backend),
                    0,
                    1,
                    1,
                    state,
                    Arc::new(AtomicU64::new(0)),
                    found,
                    control,
                    false,
                    Arc::new(Mutex::new(None)),
                    None,
                );
            }
        });
        wait_flag(&entered);
        state.lock().unwrap().job = Some(job("2"));
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let t1 = Instant::now();
        while state
            .lock()
            .unwrap()
            .job
            .as_ref()
            .map(|j| j.job_id.as_str())
            == Some("1")
        {
            assert!(t1.elapsed() < Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(30));
        control.stop();
        worker.join().unwrap();
        assert!(
            found.lock().unwrap().is_empty(),
            "hit from the previous job was queued after the switch"
        );
        assert!(
            t1.elapsed() < Duration::from_secs(1),
            "job switch took {:?}",
            t1.elapsed()
        );
    }

    #[test]
    fn miner_config_rejects_out_of_range_usage() {
        let mut cfg = cfg_for("127.0.0.1:3333");
        assert!(cfg.validate().is_ok());
        cfg.gpu_usage = 0;
        assert!(cfg.validate().is_err());
        cfg.gpu_usage = 1;
        assert!(cfg.validate().is_ok());
        cfg.gpu_usage = 10;
        cfg.cpu_usage = 101;
        assert!(cfg.validate().is_err());
        cfg.cpu_usage = 65;
        assert!(cfg.validate().is_ok());
    }

    struct CountBackend {
        counts: Arc<Mutex<Vec<u64>>>,
        delay: Duration,
    }

    impl MineBackend for CountBackend {
        fn search(
            &mut self,
            _preimage: &bbc_crypto::Hash32,
            _height: u64,
            _start: u64,
            count: u64,
            _target: bbc_types::U256,
            stop: &AtomicBool,
        ) -> Result<Vec<Candidate>, String> {
            self.counts.lock().unwrap().push(count);
            let deadline = Instant::now() + self.delay;
            while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(Vec::new())
        }

        fn name(&self) -> &'static str {
            "cpu"
        }
    }

    #[test]
    fn usage_scales_cpu_batch_and_full_speed_keeps_batch() {
        let counts = Arc::new(Mutex::new(Vec::new()));
        let backend = CountBackend {
            counts: counts.clone(),
            delay: Duration::from_millis(0),
        };
        let state = Arc::new(Mutex::new(JobState {
            job: Some(job("1")),
            ..JobState::new()
        }));
        let control = SessionControl::new();
        control.set_cpu_usage(50);
        let worker = std::thread::spawn({
            let state = state.clone();
            let control = control.clone();
            move || {
                worker_loop(
                    Box::new(backend),
                    0,
                    1,
                    32,
                    state,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(Mutex::new(Vec::new())),
                    control,
                    false,
                    Arc::new(Mutex::new(None)),
                    None,
                );
            }
        });
        let start = Instant::now();
        while counts.lock().unwrap().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        control.stop();
        worker.join().unwrap();
        assert_eq!(counts.lock().unwrap()[0], 16);

        let counts = Arc::new(Mutex::new(Vec::new()));
        let backend = CountBackend {
            counts: counts.clone(),
            delay: Duration::from_millis(0),
        };
        let control = SessionControl::new();
        let worker = std::thread::spawn({
            let state = state.clone();
            let control = control.clone();
            move || {
                worker_loop(
                    Box::new(backend),
                    0,
                    1,
                    32,
                    state,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(Mutex::new(Vec::new())),
                    control,
                    false,
                    Arc::new(Mutex::new(None)),
                    None,
                );
            }
        });
        let start = Instant::now();
        while counts.lock().unwrap().len() < 3 {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        control.stop();
        worker.join().unwrap();
        let seen = counts.lock().unwrap();
        assert!(
            seen.iter().take(3).all(|c| *c == 32),
            "full-speed CPU batches changed: {seen:?}"
        );
    }

    #[test]
    fn duty_cycle_sleep_wakes_on_job_usage_pause_and_stop() {
        let counts = Arc::new(Mutex::new(Vec::new()));
        let backend = CountBackend {
            counts: counts.clone(),
            delay: Duration::from_millis(20),
        };
        let state = Arc::new(Mutex::new(JobState {
            job: Some(job("1")),
            ..JobState::new()
        }));
        let control = SessionControl::new();
        control.set_cpu_usage(10);
        let worker = std::thread::spawn({
            let state = state.clone();
            let control = control.clone();
            move || {
                worker_loop(
                    Box::new(backend),
                    0,
                    1,
                    8,
                    state,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(Mutex::new(Vec::new())),
                    control,
                    false,
                    Arc::new(Mutex::new(None)),
                    None,
                );
            }
        });
        let start = Instant::now();
        while counts.lock().unwrap().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        // First search is ~20 ms; 10% usage would otherwise idle ~180 ms.
        std::thread::sleep(Duration::from_millis(30));
        let t0 = Instant::now();
        state.lock().unwrap().job = Some(job("2"));
        control.notify_work();
        while counts.lock().unwrap().len() < 2 {
            assert!(
                t0.elapsed() < Duration::from_millis(500),
                "new job did not wake the duty-cycle sleep"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        std::thread::sleep(Duration::from_millis(30));
        let t1 = Instant::now();
        control.set_cpu_usage(100);
        while counts.lock().unwrap().len() < 3 {
            assert!(
                t1.elapsed() < Duration::from_millis(500),
                "live usage change did not wake the duty-cycle sleep"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        control.pause();
        std::thread::sleep(Duration::from_millis(50));
        let paused_at = counts.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            counts.lock().unwrap().len(),
            paused_at,
            "pause kept hashing"
        );
        control.resume();
        let t2 = Instant::now();
        while counts.lock().unwrap().len() <= paused_at {
            assert!(
                t2.elapsed() < Duration::from_millis(500),
                "resume did not restart hashing"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let t3 = Instant::now();
        control.stop();
        worker.join().unwrap();
        assert!(
            t3.elapsed() < Duration::from_millis(500),
            "stop took {:?}",
            t3.elapsed()
        );
    }

    #[test]
    fn interruptible_wait_wakes_on_notify_without_stopping() {
        let control = SessionControl::new();
        let waiter = control.clone();
        let started = Arc::new(AtomicBool::new(false));
        let flag = started.clone();
        let handle = std::thread::spawn(move || {
            flag.store(true, Ordering::SeqCst);
            waiter.wait_interruptible(Duration::from_secs(30))
        });
        wait_flag(&started);
        std::thread::sleep(Duration::from_millis(20));
        let t0 = Instant::now();
        control.notify_work();
        assert!(!handle.join().unwrap());
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "notify wait took {:?}",
            t0.elapsed()
        );
        assert!(!control.stopped());
    }
}
