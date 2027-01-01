//! Loopback web server for the pool miner UI.
//!
//! Binds `127.0.0.1` only. Host checks block DNS rebinding. A one-time launch nonce is
//! exchanged for an in-memory session token. POSTs require JSON and a matching Origin.

use crate::VERSION;
use crate::settings::{self, Settings, SettingsPatch};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bbc_pool_miner::{
    MinerEvent, MinerSnapshot, SessionControl, SessionRuntime, Telemetry, clean_text,
    gpu_inventory, validate_payout_address,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const APP_CSS: &str = include_str!("../assets/app.css");
const FAVICON: &str = include_str!("../assets/favicon.svg");
const FAVICON_CLASSIC: &str = include_str!("../assets/favicon-classic.svg");

const MAX_BODY: usize = 16 * 1024;
/// After a session stays authorized this long, reconnect backoff resets to 1s.
const HEALTHY_SESSION: Duration = Duration::from_secs(15);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Next reconnect wait after a disconnect. A healthy authorized session resets to 1s.
fn backoff_after_disconnect(current: Duration, authorized_for: Option<Duration>) -> Duration {
    if authorized_for.is_some_and(|d| d >= HEALTHY_SESSION) {
        INITIAL_BACKOFF
    } else {
        current.max(INITIAL_BACKOFF)
    }
}

/// Double the reconnect wait, capped at 30s.
fn doubled_backoff(current: Duration) -> Duration {
    let ms = current
        .as_millis()
        .saturating_mul(2)
        .min(MAX_BACKOFF.as_millis());
    Duration::from_millis(u64::try_from(ms).unwrap_or(30_000))
}
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Serve configuration.
pub struct ServeConfig {
    /// Listen port (`0` = random).
    pub port: u16,
    /// Data directory.
    pub data: PathBuf,
    /// Open the default browser.
    pub open_browser: bool,
}

/// Constant-time byte comparison.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

fn host_ok(h: &HeaderMap, port: u16) -> bool {
    let Some(v) = h.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let v = v.to_ascii_lowercase();
    v == format!("127.0.0.1:{port}") || v == format!("localhost:{port}")
}

fn origin_ok(h: &HeaderMap, port: u16) -> bool {
    match h.get(header::ORIGIN) {
        None => true,
        Some(o) => o.to_str().is_ok_and(|o| {
            o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}")
        }),
    }
}

/// Request guard used by every route.
pub fn check_request(
    port: u16,
    token: &str,
    method: &Method,
    path: &str,
    h: &HeaderMap,
) -> Result<(), StatusCode> {
    if method != Method::GET && method != Method::POST {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    if !host_ok(h, port) {
        return Err(StatusCode::FORBIDDEN);
    }
    if !path.starts_with("/api/") {
        return if method == Method::GET {
            Ok(())
        } else {
            Err(StatusCode::METHOD_NOT_ALLOWED)
        };
    }
    let is_session = *method == Method::POST && path == "/api/session";
    if !is_session {
        let given = h
            .get("x-bbc-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if token.is_empty() || !ct_eq(given.as_bytes(), token.as_bytes()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
    }
    if !origin_ok(h, port) {
        return Err(StatusCode::FORBIDDEN);
    }
    // Wallet endpoints also refuse requests that carry no Origin at all.
    if path.starts_with("/api/wallet/") && !h.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(site) = h.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && site != "same-origin"
        && site != "none"
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if method == Method::POST {
        let ct = h
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !(ct == "application/json" || ct.starts_with("application/json;")) {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
    }
    Ok(())
}

fn random_hex(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    getrandom_fill(&mut buf)?;
    Ok(hex_encode(&buf))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn getrandom_fill(buf: &mut [u8]) -> Result<(), String> {
    getrandom::fill(buf).map_err(|e| format!("the system random generator failed: {e}"))
}

/// New 256-bit session token.
pub fn new_token() -> Result<String, String> {
    random_hex(32)
}

/// New 128-bit launch nonce.
pub fn new_nonce() -> Result<String, String> {
    random_hex(16)
}

struct LaunchNonce {
    value: String,
    expires: Instant,
    used: bool,
}

struct Run {
    control: Option<SessionControl>,
    telemetry: Option<Telemetry>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Shared application state.
#[derive(Clone)]
pub struct App {
    inner: Arc<AppInner>,
}

struct AppInner {
    token: String,
    port: u16,
    data: PathBuf,
    launch_nonce: Mutex<LaunchNonce>,
    settings: Mutex<Settings>,
    theme: Mutex<crate::theme::Theme>,
    run: Mutex<Run>,
    seq: Mutex<u64>,
    gpus: Mutex<Option<bbc_pool_miner::GpuInventory>>,
    wallet: crate::wallet_panel::WalletState,
    /// Cached Pool #1 / Pool #2 live stats for the pool picker.
    pool_directory: Mutex<Option<(Instant, Value)>>,
}

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl App {
    /// Build an app for `port`.
    pub fn new(port: u16, token: String, nonce: String, data: PathBuf) -> Self {
        let gpus = gpu_inventory();
        let settings =
            settings::load_with_opencl(&data.join("settings.json"), !gpus.opencl.is_empty());
        let theme = crate::theme::load(&data);
        Self {
            inner: Arc::new(AppInner {
                token,
                port,
                data: data.clone(),
                launch_nonce: Mutex::new(LaunchNonce {
                    value: nonce,
                    expires: Instant::now() + Duration::from_secs(60),
                    used: false,
                }),
                settings: Mutex::new(settings),
                theme: Mutex::new(theme),
                run: Mutex::new(Run {
                    control: None,
                    telemetry: None,
                    join: None,
                }),
                seq: Mutex::new(0),
                gpus: Mutex::new(Some(gpus)),
                wallet: crate::wallet_panel::WalletState::new(data),
                pool_directory: Mutex::new(None),
            }),
        }
    }

    fn gpus(&self) -> bbc_pool_miner::GpuInventory {
        let mut slot = lk(&self.inner.gpus);
        if slot.is_none() {
            *slot = Some(gpu_inventory());
        }
        slot.clone().unwrap_or_else(gpu_inventory)
    }

    fn cpu_cores() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(settings::MAX_THREADS)
    }

    /// Live miners and hashrate of Pool #1 and Pool #2 for the pool picker.
    ///
    /// Fetched by this program (the page itself only talks to localhost) and
    /// cached for 60 s. A pool that cannot be reached is reported with an error
    /// and the picker simply shows no live numbers for it.
    fn pool_directory(&self) -> Value {
        const CACHE: Duration = Duration::from_secs(60);
        {
            let c = lk(&self.inner.pool_directory);
            if let Some((at, v)) = c.as_ref()
                && at.elapsed() < CACHE
            {
                return v.clone();
            }
        }
        let one = |base: &str| -> Value {
            match bbc_pool_miner::wallet_rpc::public_https_get(base, "/api/pools") {
                Ok((200, body)) => match serde_json::from_str::<Value>(&body) {
                    Ok(j) => {
                        let pool = j.get("pools").and_then(|p| p.get(0));
                        let stats = pool.and_then(|p| p.get("poolStats"));
                        json!({
                            "miners": stats.and_then(|s| s.get("connectedMiners")).and_then(Value::as_u64).unwrap_or(0),
                            "hashrate": stats.and_then(|s| s.get("poolHashrate")).and_then(Value::as_f64).unwrap_or(0.0),
                            "fee_percent": pool.and_then(|p| p.get("poolFeePercent")).and_then(Value::as_f64),
                        })
                    }
                    Err(_) => json!({ "error": "bad pool response" }),
                },
                Ok((code, _)) => json!({ "error": format!("pool http {code}") }),
                Err(e) => json!({ "error": e }),
            }
        };
        let v = json!({
            "pool1": one("https://pool.blazarforce.net"),
            "pool2": one("https://pool2.blazarforce.net"),
        });
        *lk(&self.inner.pool_directory) = Some((Instant::now(), v.clone()));
        v
    }

    fn snapshot_json(&self) -> Value {
        self.reap_finished();
        let settings = lk(&self.inner.settings).clone();
        let (miner, logs) = {
            let run = lk(&self.inner.run);
            if let Some(t) = &run.telemetry {
                (t.snapshot(), t.logs())
            } else {
                (
                    MinerSnapshot {
                        state: "idle".into(),
                        status: "Idle".into(),
                        pool: settings.pool.clone(),
                        tls: settings.tls,
                        address: settings.address.clone(),
                        worker: settings.worker.clone(),
                        backend: settings.backend.clone(),
                        threads: settings.threads,
                        device: settings.device,
                        gpu_usage: settings.gpu_usage,
                        cpu_usage: settings.cpu_usage,
                        ..MinerSnapshot::default()
                    },
                    Vec::new(),
                )
            }
        };
        let mut seq = lk(&self.inner.seq);
        let log_json: Vec<Value> = logs
            .into_iter()
            .map(|e: MinerEvent| {
                *seq = seq.saturating_add(1);
                json!({
                    "seq": *seq,
                    "ts": e.ts,
                    "level": e.level,
                    "msg": clean_text(&e.msg, 240),
                })
            })
            .collect();
        let address_ok = settings.address_ok();
        json!({
            "version": VERSION,
            "theme": *lk(&self.inner.theme),
            "cpu_cores": Self::cpu_cores(),
            "settings": {
                "pool": settings.pool,
                "pool_choice": settings.pool_choice,
                "tls": settings.tls,
                "address": settings.address,
                "address_ok": address_ok,
                "address_error": if settings.address.is_empty() || address_ok {
                    Value::Null
                } else {
                    json!("invalid bech32m payout address")
                },
                "worker": settings.worker,
                "backend": settings.backend,
                "threads": settings.threads,
                "device": settings.device,
                "gpu_usage": settings.gpu_usage,
                "cpu_usage": settings.cpu_usage,
            },
            "miner": miner,
            "gpus": serde_json::to_value(self.gpus()).unwrap_or_else(|_| json!({})),
            "logs": log_json,
        })
    }

    /// Join a session thread that has already exited, without holding `run` across the join.
    fn reap_finished(&self) {
        let handle = {
            let mut run = lk(&self.inner.run);
            match &run.join {
                Some(j) if j.is_finished() => run.join.take(),
                _ => return,
            }
        };
        if let Some(j) = handle {
            let _ = j.join();
        }
        let mut run = lk(&self.inner.run);
        if run.join.is_none() {
            if let Some(t) = &run.telemetry {
                let state = t.snapshot().state;
                if matches!(
                    state.as_str(),
                    "connecting" | "mining" | "paused" | "stopping"
                ) {
                    t.mark_idle();
                }
            }
            run.control = None;
        }
    }

    fn start_mining(&self) -> Result<(), String> {
        self.reap_finished();
        let settings = lk(&self.inner.settings).clone();
        let cfg = settings.miner_config()?;
        let previous = {
            let mut run = lk(&self.inner.run);
            if run.control.as_ref().is_some_and(|c| !c.stopped()) {
                return Err("the miner is already running".into());
            }
            run.join.take()
        };
        if let Some(j) = previous {
            let _ = j.join();
        }
        let control = SessionControl::new();
        control.apply_config(&cfg);
        let telemetry = Telemetry::new(&cfg);
        let c = control.clone();
        let t = telemetry.clone();
        let join = std::thread::spawn(move || {
            // Workers and the GPU DAG stay open across reconnects. Stop shuts them down.
            // Fatal errors (bad GPU, rejected auth) leave telemetry at `error` and are
            // not retried. A healthy authorized session resets backoff to 1s.
            let runtime = match SessionRuntime::start(&cfg, &c, &t) {
                Ok(runtime) => runtime,
                Err(_) => return,
            };
            let mut backoff = INITIAL_BACKOFF;
            loop {
                if c.user_stopped() {
                    break;
                }
                let started = Instant::now();
                match runtime.run_connection(&cfg, &c, &t) {
                    Ok(()) => break,
                    Err(_) if c.user_stopped() => break,
                    Err(_) if t.snapshot().state == "error" => break,
                    Err(e) => {
                        let authorized_for = if t.snapshot().state == "mining" {
                            Some(started.elapsed())
                        } else {
                            None
                        };
                        backoff = backoff_after_disconnect(backoff, authorized_for);
                        t.note_retry(&e);
                        if c.wait_for_stop(backoff) {
                            break;
                        }
                        backoff = doubled_backoff(backoff);
                    }
                }
            }
            runtime.shutdown(&c, &t);
            if t.snapshot().state != "error" {
                t.mark_idle();
            }
        });
        let mut run = lk(&self.inner.run);
        if run.control.as_ref().is_some_and(|c| !c.stopped()) || run.join.is_some() {
            control.stop();
            drop(run);
            let _ = join.join();
            return Err("the miner is already running".into());
        }
        run.control = Some(control);
        run.telemetry = Some(telemetry);
        run.join = Some(join);
        Ok(())
    }

    /// Signal stop without holding the session mutex, then wait briefly for idle.
    ///
    /// The mining thread is not joined while `run` is locked, and this function does not
    /// wait on a mutex the mining loop holds. Socket shutdown plus the stop flag unblocks
    /// Stratum reads and backoff sleeps on Windows and Unix.
    fn stop_mining(&self) {
        self.reap_finished();
        let (control, telemetry) = {
            let run = lk(&self.inner.run);
            (run.control.clone(), run.telemetry.clone())
        };
        if let Some(c) = &control {
            c.stop();
        }
        if let Some(t) = &telemetry {
            t.begin_stopping();
        }
        let deadline = Instant::now() + Duration::from_millis(900);
        while Instant::now() < deadline {
            let done = telemetry
                .as_ref()
                .is_none_or(|t| matches!(t.snapshot().state.as_str(), "idle" | "error"));
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.reap_finished();
    }

    async fn handle(&self, req: Request) -> Response {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let headers = req.headers().clone();
        if let Err(status) =
            check_request(self.inner.port, &self.inner.token, &method, &path, &headers)
        {
            return (status, "forbidden").into_response();
        }
        if method == Method::GET {
            return self.handle_get(&path);
        }
        let body = match axum::body::to_bytes(req.into_body(), MAX_BODY).await {
            Ok(b) => b,
            Err(_) => {
                return json_status(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({"error": "body too large"}),
                );
            }
        };
        self.handle_post(&path, &body)
    }

    fn handle_get(&self, path: &str) -> Response {
        match path {
            "/" | "/index.html" => asset(
                "text/html; charset=utf-8",
                crate::theme::render_index(INDEX_HTML, *lk(&self.inner.theme)),
            ),
            "/app.js" => asset("text/javascript; charset=utf-8", APP_JS),
            "/app.css" => asset("text/css; charset=utf-8", APP_CSS),
            "/favicon.svg" => asset(
                "image/svg+xml",
                match *lk(&self.inner.theme) {
                    crate::theme::Theme::Gold => FAVICON,
                    crate::theme::Theme::Classic => FAVICON_CLASSIC,
                },
            ),
            "/favicon-gold.svg" => asset("image/svg+xml", FAVICON),
            "/favicon-classic.svg" => asset("image/svg+xml", FAVICON_CLASSIC),
            "/api/state" => json_ok(self.snapshot_json()),
            "/api/pool-directory" => json_ok(self.pool_directory()),
            _ => (StatusCode::NOT_FOUND, "not found").into_response(),
        }
    }

    fn handle_post(&self, path: &str, body: &[u8]) -> Response {
        if path.starts_with("/api/wallet/") {
            return self.wallet_post(path, body);
        }
        match path {
            "/api/session" => self.session(body),
            "/api/settings" => self.patch_settings(body),
            "/api/theme" => self.set_theme(body),
            "/api/validate-address" => self.validate_address(body),
            "/api/mine/start" => match self.start_mining() {
                Ok(()) => json_ok(self.snapshot_json()),
                Err(e) => json_status(StatusCode::BAD_REQUEST, json!({"error": e})),
            },
            "/api/mine/stop" => {
                self.stop_mining();
                json_ok(self.snapshot_json())
            }
            "/api/mine/pause" => match self.set_paused(true) {
                Ok(()) => json_ok(self.snapshot_json()),
                Err(e) => json_status(StatusCode::BAD_REQUEST, json!({"error": e})),
            },
            "/api/mine/resume" => match self.set_paused(false) {
                Ok(()) => json_ok(self.snapshot_json()),
                Err(e) => json_status(StatusCode::BAD_REQUEST, json!({"error": e})),
            },
            _ => (StatusCode::NOT_FOUND, "not found").into_response(),
        }
    }

    fn wallet_post(&self, path: &str, body: &[u8]) -> Response {
        let v: Value = if body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => {
                    return json_status(StatusCode::BAD_REQUEST, json!({"error": "bad json"}));
                }
            }
        };
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let opt = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let w = &self.inner.wallet;
        let r: Result<Value, String> = match path {
            "/api/wallet/status" => Ok(w.status()),
            "/api/wallet/create" => w.create(
                &s("password"),
                &s("confirm"),
                v.get("saved_ack").and_then(Value::as_bool).unwrap_or(false),
            ),
            "/api/wallet/backup-saved" => Ok(w.backup_saved(&s("address"))),
            "/api/wallet/import" => w.import(&s("keystore_b64"), &s("password")),
            "/api/wallet/select" => w.select(&s("address")),
            "/api/wallet/node" => w.set_node(&s("node")),
            "/api/wallet/refresh" => w.refresh(opt("address").as_deref()),
            "/api/wallet/send/prepare" => w.prepare(
                opt("from").as_deref(),
                &s("to"),
                &s("amount"),
                &s("password"),
            ),
            "/api/wallet/send/confirm" => w.confirm(&s("id")),
            "/api/wallet/send/cancel" => Ok(w.cancel(&s("id"))),
            "/api/wallet/tx" => w.tx_status(&s("txid")),
            _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
        };
        match r {
            Ok(v) => json_ok(v),
            Err(e) => json_status(StatusCode::BAD_REQUEST, json!({ "error": e })),
        }
    }

    fn session(&self, body: &[u8]) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SessionReq {
            nonce: String,
        }
        let Ok(req) = serde_json::from_slice::<SessionReq>(body) else {
            return json_status(StatusCode::BAD_REQUEST, json!({"error": "bad json"}));
        };
        let mut n = lk(&self.inner.launch_nonce);
        if n.used || Instant::now() > n.expires || !ct_eq(req.nonce.as_bytes(), n.value.as_bytes())
        {
            return json_status(
                StatusCode::UNAUTHORIZED,
                json!({"error": "invalid or expired nonce"}),
            );
        }
        n.used = true;
        json_ok(json!({ "token": self.inner.token }))
    }

    fn patch_settings(&self, body: &[u8]) -> Response {
        let Ok(patch) = serde_json::from_slice::<SettingsPatch>(body) else {
            return json_status(StatusCode::BAD_REQUEST, json!({"error": "bad json"}));
        };
        self.reap_finished();
        let live = {
            let run = lk(&self.inner.run);
            run.control.as_ref().is_some_and(|c| !c.stopped())
        };
        if live && !settings::patch_is_live_usage(&patch) {
            return json_status(
                StatusCode::CONFLICT,
                json!({"error": "stop mining before changing settings"}),
            );
        }
        let mut settings = lk(&self.inner.settings);
        if let Err(e) = settings::apply_patch(&mut settings, &patch) {
            return json_status(StatusCode::BAD_REQUEST, json!({"error": e}));
        }
        let gpu_usage = settings.gpu_usage;
        let cpu_usage = settings.cpu_usage;
        let _ = settings::save(&self.inner.data.join("settings.json"), &settings);
        drop(settings);
        if live {
            let run = lk(&self.inner.run);
            if let Some(control) = &run.control {
                control.set_gpu_usage(gpu_usage);
                control.set_cpu_usage(cpu_usage);
            }
            if let Some(tel) = &run.telemetry {
                tel.note_usage(gpu_usage, cpu_usage);
            }
        }
        json_ok(self.snapshot_json())
    }

    fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.reap_finished();
        let (control, telemetry) = {
            let run = lk(&self.inner.run);
            (run.control.clone(), run.telemetry.clone())
        };
        let Some(control) = control else {
            return Err("the miner is not running".into());
        };
        if control.stopped() {
            return Err("the miner is not running".into());
        }
        if paused {
            control.pause();
        } else {
            control.resume();
        }
        if let Some(tel) = telemetry {
            tel.note_pause(paused);
        }
        Ok(())
    }

    /// Save the visual theme. Allowed while mining; does not touch mining settings.
    fn set_theme(&self, body: &[u8]) -> Response {
        let Ok(req) = serde_json::from_slice::<crate::theme::ThemeFile>(body) else {
            return json_status(StatusCode::BAD_REQUEST, json!({"error": "unknown theme"}));
        };
        let mut theme = lk(&self.inner.theme);
        if let Err(e) = crate::theme::save(&self.inner.data, req.theme) {
            return json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": format!("could not save theme: {e}")}),
            );
        }
        *theme = req.theme;
        json_ok(json!({ "theme": req.theme }))
    }

    fn validate_address(&self, body: &[u8]) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct AddrReq {
            address: String,
        }
        let Ok(req) = serde_json::from_slice::<AddrReq>(body) else {
            return json_status(StatusCode::BAD_REQUEST, json!({"error": "bad json"}));
        };
        match validate_payout_address(&req.address) {
            Ok(_) => json_ok(json!({ "ok": true })),
            Err(e) => json_ok(json!({ "ok": false, "error": e })),
        }
    }
}

fn asset(ctype: &'static str, body: impl Into<Body>) -> Response {
    let mut res = Response::new(body.into());
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        ctype
            .parse()
            .unwrap_or(header::HeaderValue::from_static("text/plain")),
    );
    apply_security(h);
    res
}

fn json_ok(v: Value) -> Response {
    json_status(StatusCode::OK, v)
}

fn json_status(status: StatusCode, v: Value) -> Response {
    let mut res = (status, axum::Json(v)).into_response();
    apply_security(res.headers_mut());
    res
}

fn apply_security(h: &mut HeaderMap) {
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        CSP.parse()
            .unwrap_or(header::HeaderValue::from_static("default-src 'none'")),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
}

/// Program and arguments that open `url` without a shell.
///
/// Windows uses `rundll32 url.dll,FileProtocolHandler` (not `cmd /C start`) so the URL is
/// an argument, not a command line. macOS uses `open`. Other Unix uses `xdg-open`.
pub fn browser_launch(
    windows: bool,
    macos: bool,
    system_root: Option<&OsStr>,
    url: &str,
) -> (PathBuf, Vec<String>) {
    if windows {
        let rundll = system_root
            .map(Path::new)
            .unwrap_or_else(|| Path::new(r"C:\Windows"))
            .join("System32")
            .join("rundll32.exe");
        (
            rundll,
            vec!["url.dll,FileProtocolHandler".into(), url.into()],
        )
    } else if macos {
        (PathBuf::from("open"), vec![url.into()])
    } else {
        (PathBuf::from("xdg-open"), vec![url.into()])
    }
}

/// Open `url` with the system's default handler.
pub fn open_browser(url: &str) {
    let (program, args) = browser_launch(
        cfg!(windows),
        cfg!(target_os = "macos"),
        std::env::var_os("SystemRoot").as_deref(),
        url,
    );
    let r = std::process::Command::new(program).args(args).spawn();
    if r.is_err() {
        eprintln!("Could not open a browser. Open the address above yourself.");
    }
}

/// Bind, print the one-time launch URL and serve until the process ends.
pub async fn serve(cfg: ServeConfig) -> Result<(), String> {
    std::fs::create_dir_all(&cfg.data).map_err(|e| format!("data dir: {e}"))?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", cfg.port))
        .await
        .map_err(|e| format!("cannot listen on 127.0.0.1:{}: {e}", cfg.port))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = new_token()?;
    let nonce = new_nonce()?;
    let app = App::new(port, token, nonce.clone(), cfg.data.clone());
    let url = format!("http://127.0.0.1:{port}/#n={nonce}");
    println!("BBC Pool Miner is running.");
    println!("Open this one-time address within a minute (it expires after the first use):");
    println!("{url}");
    println!("Close this window or press Ctrl+C to quit (mining stops with it).");
    if cfg.open_browser {
        open_browser(&url);
    }
    let handler = app.clone();
    let router = axum::Router::new().fallback(move |req: Request| {
        let a = handler.clone();
        async move { a.handle(req).await }
    });
    axum::serve(listener, router)
        .await
        .map_err(|e| e.to_string())?;
    app.stop_mining();
    Ok(())
}

/// Router for tests (token already minted, nonce unused).
pub fn test_router(app: App) -> axum::Router {
    axum::Router::new().fallback(move |req: Request| {
        let a = app.clone();
        async move { a.handle(req).await }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use bbc_pool_miner::sanitize_worker;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn assets_are_embedded_and_xss_safe() {
        for (name, s) in [("html", INDEX_HTML), ("js", APP_JS), ("css", APP_CSS)] {
            assert!(!s.is_empty(), "{name}");
            assert!(!s.contains("https://"), "{name}: remote url");
        }
        assert!(APP_JS.contains("/api/mine/stop"));
        assert!(APP_JS.contains("/api/mine/pause"));
        assert!(APP_JS.contains("gpu_usage"));
        assert!(INDEX_HTML.contains("id=\"gpuusage\""));
        assert!(INDEX_HTML.contains("data-usage=\"25\""));
        assert!(INDEX_HTML.contains("data-usage=\"80\""));
        assert!(APP_JS.contains("Stopping…"));
        assert!(!INDEX_HTML.contains("<script>") && !INDEX_HTML.contains(" style="));
        assert!(!INDEX_HTML.contains(" onclick="));
        assert!(!APP_JS.contains("innerHTML") && !APP_JS.contains("eval("));
        assert!(!APP_CSS.contains("url(http"));
        assert!(INDEX_HTML.contains("pool.blazarforce.net:3333"));
        assert!(INDEX_HTML.contains("pool.blazarforce.net:3334"));
        assert!(INDEX_HTML.contains("Beta · AI security-reviewed, not yet independently audited."));
    }

    #[test]
    fn gpu_selector_rebuilds_only_when_the_device_list_changes() {
        assert!(APP_JS.contains("let lastGpuSig = '';"));
        assert!(APP_JS.contains("hwTab + '|' + JSON.stringify(list) + '|' + err"));
        assert!(APP_JS.contains("if (gpuSig !== lastGpuSig)"));
        assert!(APP_JS.contains("sel.value = pick();"));
        assert!(APP_JS.contains("sel.disabled = running || !list.length;"));
        assert!(
            !APP_JS.contains("sel.replaceChildren();\n      if (!list.length)"),
            "devsel options must not be rebuilt on every poll"
        );
        assert!(APP_JS.contains("let lastHwSig = '';"));
        assert!(APP_JS.contains("if (hwSig !== lastHwSig)"));
        assert!(
            APP_JS.contains("if (document.activeElement !== $('tls')) $('tls').checked = !!s.tls;")
        );
    }

    #[test]
    fn session_tokens_come_from_getrandom() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert_eq!(a.len(), 64, "{a}");
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        let nonce = new_nonce().unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn windows_browser_launch_does_not_use_a_shell() {
        let url = "http://127.0.0.1:9/#n=abc";
        let (prog, args) = browser_launch(true, false, Some(OsStr::new(r"C:\Windows")), url);
        assert!(prog.ends_with("rundll32.exe"), "{}", prog.display());
        assert_eq!(
            args,
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()]
        );
        let text = prog.to_string_lossy().to_ascii_lowercase();
        assert!(!text.contains("cmd.exe"));
        assert!(
            !args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("start"))
        );
        let (mac, mac_args) = browser_launch(false, true, None, url);
        assert_eq!(mac, PathBuf::from("open"));
        assert_eq!(mac_args, vec![url.to_string()]);
        let (unix, unix_args) = browser_launch(false, false, None, url);
        assert_eq!(unix, PathBuf::from("xdg-open"));
        assert_eq!(unix_args, vec![url.to_string()]);
    }

    #[test]
    fn host_and_token_guard() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "127.0.0.1:9".parse().unwrap());
        assert!(check_request(9, "tok", &Method::GET, "/", &h).is_ok());
        h.insert(header::HOST, "evil.example:9".parse().unwrap());
        assert_eq!(
            check_request(9, "tok", &Method::GET, "/", &h),
            Err(StatusCode::FORBIDDEN)
        );
        h.insert(header::HOST, "127.0.0.1:9".parse().unwrap());
        assert_eq!(
            check_request(9, "tok", &Method::GET, "/api/state", &h),
            Err(StatusCode::UNAUTHORIZED)
        );
        h.insert("x-bbc-token", "tok".parse().unwrap());
        assert!(check_request(9, "tok", &Method::GET, "/api/state", &h).is_ok());
    }

    #[tokio::test]
    async fn session_and_state_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bbc-pool-ui-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = App::new(
            9,
            "tokentokentoken".into(),
            "abcdabcdabcdabcdabcdabcdabcdabcd".into(),
            dir,
        );
        let router = test_router(app);
        let req = Request::builder()
            .method("POST")
            .uri("/api/session")
            .header("host", "127.0.0.1:9")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"nonce":"abcdabcdabcdabcdabcdabcdabcdabcd"}"#,
            ))
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["token"], "tokentokentoken");

        let req = Request::builder()
            .uri("/api/state")
            .header("host", "127.0.0.1:9")
            .header("x-bbc-token", "tokentokentoken")
            .body(Body::empty())
            .unwrap();
        let res = router.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["settings"]["device"], 0);
        assert_eq!(v["settings"]["gpu_usage"], 100);
        assert_eq!(v["settings"]["cpu_usage"], 100);
        assert_eq!(v["gpus"]["opencl_linked"], true);
        assert_eq!(v["gpus"]["cuda_linked"], false);
        let opencl = v["gpus"]["opencl"].as_array().unwrap();
        if opencl.is_empty() {
            assert_eq!(v["settings"]["backend"], "cpu");
            assert_eq!(v["settings"]["pool"], "pool.blazarforce.net:3334");
        } else {
            assert_eq!(v["settings"]["backend"], "opencl");
            assert_eq!(v["settings"]["pool"], "pool.blazarforce.net:3333");
        }
        assert!(sanitize_worker(v["settings"]["worker"].as_str().unwrap()).is_ok());
    }

    async fn state_of(router: &axum::Router) -> Value {
        let req = Request::builder()
            .uri("/api/state")
            .header("host", "127.0.0.1:9")
            .header("x-bbc-token", "tokentokentoken")
            .body(Body::empty())
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn stop_wakes_reconnect_backoff_and_returns_to_idle() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let dir = std::env::temp_dir().join(format!(
            "bbc-pool-ui-reconnect-{}-{port}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let address = bbc_pool_protocol::encode_mainnet(&bbc_crypto::Address([0x31; 32]));
        let settings = json!({
            "pool": format!("127.0.0.1:{port}"),
            "tls": false,
            "address": address,
            "worker": "rig1",
            "backend": "cpu",
            "threads": 1,
            "device": 0
        });
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        let app = App::new(9, "tokentokentoken".into(), "ab".repeat(16), dir);
        let router = test_router(app);
        let start = Request::builder()
            .method("POST")
            .uri("/api/mine/start")
            .header("host", "127.0.0.1:9")
            .header("content-type", "application/json")
            .header("x-bbc-token", "tokentokentoken")
            .body(Body::from("{}"))
            .unwrap();
        let res = router.clone().oneshot(start).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let v = state_of(&router).await;
            let status = v["miner"]["status"].as_str().unwrap_or("");
            if status.contains("Reconnecting") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "miner did not start reconnecting: {v}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let t0 = Instant::now();
        let stop = Request::builder()
            .method("POST")
            .uri("/api/mine/stop")
            .header("host", "127.0.0.1:9")
            .header("content-type", "application/json")
            .header("x-bbc-token", "tokentokentoken")
            .body(Body::from("{}"))
            .unwrap();
        let res = tokio::time::timeout(Duration::from_secs(2), router.clone().oneshot(stop))
            .await
            .expect("stop hung in the reconnect backoff")
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let mut state = v["miner"]["state"].as_str().unwrap_or("").to_string();
        let deadline = Instant::now() + Duration::from_secs(2);
        while state != "idle" && Instant::now() < deadline {
            state = state_of(&router).await["miner"]["state"]
                .as_str()
                .unwrap_or("")
                .to_string();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state, "idle", "{v}");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "stop took {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn reconnect_backoff_resets_after_a_healthy_session() {
        let grown = doubled_backoff(doubled_backoff(INITIAL_BACKOFF));
        assert_eq!(grown, Duration::from_secs(4));
        assert_eq!(
            backoff_after_disconnect(grown, Some(Duration::from_secs(15))),
            INITIAL_BACKOFF
        );
        assert_eq!(
            backoff_after_disconnect(grown, Some(Duration::from_secs(14))),
            grown
        );
        assert_eq!(backoff_after_disconnect(grown, None), grown);
        assert_eq!(doubled_backoff(Duration::from_secs(16)), MAX_BACKOFF);
    }
    #[tokio::test]
    async fn theme_defaults_to_gold_and_survives_restart() {
        let dir = std::env::temp_dir().join(format!("bbc-pool-ui-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mining = r#"{"worker":"rig1","gpu_usage":80,"cpu_usage":50}"#;
        std::fs::write(dir.join("settings.json"), mining).unwrap();
        let make = || {
            test_router(App::new(
                9,
                "tokentokentoken".into(),
                "ab".repeat(16),
                dir.clone(),
            ))
        };
        async fn call(
            router: &axum::Router,
            method: &str,
            path: &str,
            body: &str,
            auth: bool,
        ) -> (StatusCode, String) {
            let mut b = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:9")
                .header("content-type", "application/json");
            if auth {
                b = b.header("x-bbc-token", "tokentokentoken");
            }
            let res = router
                .clone()
                .oneshot(b.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        }

        let router = make();
        assert_eq!(state_of(&router).await["theme"], "gold");
        assert!(
            call(&router, "GET", "/", "", false)
                .await
                .1
                .contains("data-theme=\"gold\"")
        );
        assert_eq!(
            call(&router, "GET", "/favicon.svg", "", false).await.1,
            FAVICON
        );
        let classic = r#"{"theme":"classic"}"#;
        assert_eq!(
            call(&router, "POST", "/api/theme", classic, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&router, "POST", "/api/theme", r#"{"theme":"other"}"#, true)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call(&router, "POST", "/api/theme", classic, true).await.0,
            StatusCode::OK
        );
        drop(router);

        let router = make();
        assert_eq!(state_of(&router).await["theme"], "classic");
        let (_, html) = call(&router, "GET", "/", "", false).await;
        assert!(html.contains("<html lang=\"en\" data-theme=\"classic\">"));
        assert!(html.contains("<img id=\"brandicon\" src=\"/favicon-classic.svg\""));
        assert_eq!(
            call(&router, "GET", "/favicon.svg", "", false).await.1,
            FAVICON_CLASSIC
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("settings.json")).unwrap(),
            mining
        );
        assert_eq!(
            call(&router, "POST", "/api/theme", r#"{"theme":"gold"}"#, true)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(crate::theme::load(&dir), crate::theme::Theme::Gold);
        std::fs::write(dir.join("theme.json"), "broken").unwrap();
        assert_eq!(crate::theme::load(&dir), crate::theme::Theme::Gold);
        assert!(APP_CSS.contains(":root[data-theme=\"classic\"]"));
        assert!(APP_CSS.contains(":root[data-theme=\"gold\"]"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_round_trip() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"BBCKEYS1\x00\xff"] {
            let enc = crate::wallet_panel::b64_encode(data);
            assert_eq!(crate::wallet_panel::b64_decode(&enc).unwrap(), data);
        }
    }

    #[tokio::test]
    async fn wallet_endpoints_require_token_and_origin() {
        let dir = std::env::temp_dir().join(format!("bbc-ui-wallet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = App::new(9, "tok".into(), "nonce".into(), dir.clone());
        let router = test_router(app);
        let call = |origin: Option<&'static str>, token: Option<&'static str>| {
            let mut b = Request::builder()
                .method("POST")
                .uri("/api/wallet/status")
                .header("host", "127.0.0.1:9")
                .header("content-type", "application/json");
            if let Some(o) = origin {
                b = b.header("origin", o);
            }
            if let Some(t) = token {
                b = b.header("x-bbc-token", t);
            }
            b.body(Body::from("{}")).unwrap()
        };
        let res = router
            .clone()
            .oneshot(call(Some("http://127.0.0.1:9"), Some("tok")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = router
            .clone()
            .oneshot(call(None, Some("tok")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = router
            .clone()
            .oneshot(call(Some("http://evil.example"), Some("tok")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = router
            .clone()
            .oneshot(call(Some("http://127.0.0.1:9"), None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let res = router
            .clone()
            .oneshot(call(Some("http://127.0.0.1:9"), Some("wrong")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
