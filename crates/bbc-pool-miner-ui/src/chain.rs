//! Chain access for the built-in wallet.
//!
//! Two kinds of endpoint:
//! * The public explorer (HTTPS, GET-only JSON API) for live balance, per-address history
//!   and confirmations. This is the default, so Windows users need no local node.
//! * A node JSON-RPC, needed to simulate and broadcast a send. It may be a local node
//!   (plain HTTP on loopback) or an HTTPS node URL the user sets.
//!
//! Every network call goes through one throttle that keeps at least 150 ms between calls.

use bbc_pool_miner::wallet::NodeRpc;
use bbc_pool_protocol::rpc::RpcClient;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Default public read source: the BBC block explorer.
pub const DEFAULT_EXPLORER: &str = "https://explorer.blazarforce.net";
/// Default node RPC for sends when the user chooses a local node.
pub const DEFAULT_LOCAL_RPC: &str = "http://127.0.0.1:8645/rpc";
/// Minimum spacing between network calls.
pub const MIN_CALL_GAP: Duration = Duration::from_millis(150);
/// How often the wallet refreshes balance and activity.
pub const REFRESH_SECS: u64 = 20;

static LAST_CALL: Mutex<Option<Instant>> = Mutex::new(None);

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Block until at least MIN_CALL_GAP has passed since the previous network call.
pub fn throttle() {
    let mut last = lk(&LAST_CALL);
    if let Some(t) = *last {
        let elapsed = t.elapsed();
        if elapsed < MIN_CALL_GAP {
            std::thread::sleep(MIN_CALL_GAP - elapsed);
        }
    }
    *last = Some(Instant::now());
}

const MAX_RESPONSE: usize = 2 * 1024 * 1024;

/// Minimal HTTPS GET returning the response body for status 200, or the status for 404.
fn https_get(base: &str, path: &str) -> Result<(u16, String), String> {
    let host = base
        .strip_prefix("https://")
        .ok_or("explorer URL must start with https://")?
        .trim_end_matches('/');
    if host.is_empty() || host.contains('/') || host.contains('@') {
        return Err("bad explorer host".into());
    }
    let timeout = Duration::from_secs(10);
    let addrs: Vec<_> = (host, 443u16)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .collect();
    let mut tcp = None;
    let mut last_err = String::from("no address");
    for a in &addrs {
        match TcpStream::connect_timeout(a, timeout) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    let mut tcp = tcp.ok_or_else(|| format!("cannot connect to {host}: {last_err}"))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let cfg = bbc_pool_miner::tls::client_config(None)?;
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| "bad explorer host name".to_string())?;
    let mut conn = rustls::ClientConnection::new(cfg, name).map_err(|e| e.to_string())?;
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: bbc-pool-miner-ui\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(req.as_bytes())
        .map_err(|e| format!("{host}: {e}"))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_RESPONSE {
                    return Err("explorer response too large".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
            Err(e) => {
                if raw.is_empty() {
                    return Err(format!("{host}: {e}"));
                }
                break;
            }
        }
    }
    parse_http(&raw)
}

fn parse_http(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("bad HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("bad HTTP status")?;
    let chunked = lines.any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    if chunked {
        body = dechunk(&body)?;
    }
    Ok((status, String::from_utf8_lossy(&body).to_string()))
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let pos = b
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("bad chunked body")?;
        let size_txt = String::from_utf8_lossy(&b[..pos]);
        let size = usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "bad chunk size")?;
        b = &b[pos + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len() < size {
            return Err("truncated chunked body".into());
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size..];
        if b.starts_with(b"\r\n") {
            b = &b[2..];
        }
    }
}

/// Plain HTTP/1.1 JSON-RPC POST to an http:// URL (used for loopback nodes and tests).
fn http_rpc(url: &str, method: &str, params: &Value) -> Result<Value, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("node URL must start with http:// or https://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/rpc"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "bad node port")?),
        None => (authority, 80),
    };
    let timeout = Duration::from_secs(15);
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve node: {e}"))?
        .next()
        .ok_or("cannot resolve node")?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("cannot reach the node at {authority}: {e}"))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tcp.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    tcp.take(MAX_RESPONSE as u64)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    let (_, text) = parse_http(&raw)?;
    rpc_result(&text)
}

fn rpc_result(text: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|_| "node returned invalid JSON")?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
        if code == -32006 {
            return Err(format!(
                "rpc error {code}: {msg}. The node refuses transactions: it needs rpc_allow_writes = true."
            ));
        }
        return Err(format!("rpc error {code}: {msg}"));
    }
    v.get("result")
        .cloned()
        .ok_or_else(|| "node response has no result".into())
}

/// Where sends are simulated and broadcast.
#[derive(Clone, Debug)]
pub enum SendRpc {
    /// Loopback node through the existing loopback-only client.
    Loopback(String),
    /// Plain HTTP node (loopback mock in tests).
    Http(String),
    /// HTTPS node.
    Https(String),
}

/// HTTPS JSON-RPC POST.
fn https_rpc(base: &str, method: &str, params: &Value) -> Result<Value, String> {
    let rest = base.strip_prefix("https://").ok_or("bad https node URL")?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/rpc".to_string()),
    };
    let host = host.to_string();
    let timeout = Duration::from_secs(15);
    let addr = (host.as_str(), 443u16)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .next()
        .ok_or("cannot resolve node")?;
    let mut tcp = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("cannot connect to {host}: {e}"))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let cfg = bbc_pool_miner::tls::client_config(None)?;
    let name = rustls::pki_types::ServerName::try_from(host.clone())
        .map_err(|_| "bad node host name".to_string())?;
    let mut conn = rustls::ClientConnection::new(cfg, name).map_err(|e| e.to_string())?;
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(req.as_bytes())
        .map_err(|e| format!("{host}: {e}"))?;
    let mut raw = Vec::new();
    let _ = tls.read_to_end(&mut raw);
    let (status, text) = parse_http(&raw)?;
    if status == 405 || status == 404 {
        return Err(format!(
            "{host} does not accept JSON-RPC (HTTP {status}); it is not a node RPC"
        ));
    }
    rpc_result(&text)
}

impl SendRpc {
    /// Parse a user node URL. Plain HTTP is allowed for loopback only.
    pub fn parse(url: &str) -> Result<Self, String> {
        let url = url.trim();
        if url.len() > 2048 {
            return Err("node URL too long".into());
        }
        if url.starts_with("https://") {
            return Ok(Self::Https(url.to_string()));
        }
        if let Some(rest) = url.strip_prefix("http://") {
            let authority = rest.split('/').next().unwrap_or("");
            let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
            let host = host.trim_start_matches('[').trim_end_matches(']');
            let loopback = host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !loopback {
                return Err("plain HTTP node URLs are allowed only on this computer (127.0.0.1); use https:// for a remote node".into());
            }
            RpcClient::connect(url).map_err(|e| e.to_string())?;
            return Ok(Self::Loopback(url.to_string()));
        }
        Err("node URL must start with http://127.0.0.1 or https://".into())
    }
}

impl NodeRpc for SendRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        throttle();
        match self {
            Self::Loopback(url) => RpcClient::connect(url)
                .map_err(|e| e.to_string())?
                .call(method, params)
                .map_err(|e| e.to_string()),
            Self::Http(url) => http_rpc(url, method, &params),
            Self::Https(url) => https_rpc(url, method, &params),
        }
    }
}

/// Public explorer reader.
#[derive(Clone, Debug)]
pub struct Explorer {
    /// Base URL, e.g. https://explorer.blazarforce.net
    pub base: String,
}

impl Explorer {
    fn get(&self, path: &str) -> Result<(u16, Value), String> {
        throttle();
        let (status, body) = https_get(&self.base, path)?;
        let v = serde_json::from_str(&body).unwrap_or(Value::Null);
        Ok((status, v))
    }

    /// Chain status: height and recommended confirmations.
    pub fn status(&self) -> Result<Value, String> {
        let (s, v) = self.get("/api/status")?;
        if s != 200 {
            return Err(format!("explorer status HTTP {s}"));
        }
        Ok(v)
    }

    /// Address balance and recent transactions.
    pub fn address(&self, address: &str) -> Result<Value, String> {
        let (s, v) = self.get(&format!("/api/address/{address}"))?;
        if s != 200 {
            return Err(format!("explorer address HTTP {s}"));
        }
        Ok(v)
    }

    /// One transaction, or None if unknown.
    pub fn tx(&self, txid: &str) -> Result<Option<Value>, String> {
        let (s, v) = self.get(&format!("/api/tx/{txid}"))?;
        if s == 404 {
            return Ok(None);
        }
        if s != 200 {
            return Err(format!("explorer tx HTTP {s}"));
        }
        Ok(Some(v))
    }
}
