//! Chain access for the built-in wallet.
//!
//! Two kinds of endpoint:
//! * The public explorer (HTTPS, GET-only JSON API) for live balance, per-address history
//!   and confirmations. This is the default, so Windows users need no local node.
//! * A node JSON-RPC, needed to simulate and broadcast a send. The default is the public
//!   HTTPS node. The user may instead choose a local node (plain HTTP on loopback) or
//!   another HTTPS node URL.
//!
//! Every network call goes through one throttle that keeps at least 150 ms between calls.

use crate::wallet::NodeRpc;
use bbc_pool_protocol::rpc::RpcClient;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Default public read source: the BBC block explorer.
pub const DEFAULT_EXPLORER: &str = "https://explorer.blazarforce.net";
/// Default public node RPC for wallet sends and balance queries.
pub const DEFAULT_PUBLIC_RPC: &str = "https://rpc.blazarforce.net/rpc";
/// Default node RPC for sends when the user chooses a local node.
pub const DEFAULT_LOCAL_RPC: &str = "http://127.0.0.1:8645/rpc";
/// Minimum spacing between network calls.
pub const MIN_CALL_GAP: Duration = Duration::from_millis(150);
/// How often the wallet refreshes balance and activity.
pub const REFRESH_SECS: u64 = 20;

static LAST_CALL: Mutex<Option<Instant>> = Mutex::new(None);
static NETWORK_GATE: Mutex<()> = Mutex::new(());

/// Serializes wallet network calls and records when each one finishes.
struct NetworkCall(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for NetworkCall {
    fn drop(&mut self) {
        *lk(&LAST_CALL) = Some(Instant::now());
    }
}

fn begin_call() -> NetworkCall {
    let gate = lk(&NETWORK_GATE);
    throttle();
    NetworkCall(gate)
}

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

/// Throttled HTTPS GET of a public JSON endpoint (at least 150 ms after the previous
/// network call). Returns the HTTP status and body.
pub fn public_https_get(base: &str, path: &str) -> Result<(u16, String), String> {
    throttle();
    https_get(base, path)
}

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
    let cfg = crate::tls::client_config(None)?;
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

/// Readable message for a server that is limiting requests.
pub fn rate_limit_message(raw: &[u8], method: &str) -> String {
    let head = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(raw, |i| &raw[..i]);
    let head = String::from_utf8_lossy(head);
    let retry = head.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("retry-after") {
            v.trim()
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0 && *n <= 3600)
        } else {
            None
        }
    });
    let wait = match retry {
        Some(1) => "1 second".to_string(),
        Some(n) => format!("{n} seconds"),
        None => "a minute".to_string(),
    };
    match method {
        "bbc_sendRawTransaction" => format!(
            "Too many requests to the node (HTTP 429). The node did not accept this broadcast. Wait {wait}, check your wallet activity, and prepare the send again."
        ),
        "explorer" => format!(
            "Too many requests to the explorer (HTTP 429). Wait {wait} and refresh your wallet."
        ),
        _ => format!(
            "Too many requests to the node (HTTP 429). Wait {wait} and try again. This request was not retried."
        ),
    }
}

fn http_status(raw: &[u8]) -> Option<u16> {
    let end = raw.iter().position(|b| *b == b'\n').unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end])
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn rpc_response(raw: &[u8], method: &str) -> Result<Value, String> {
    if http_status(raw) == Some(429) {
        return Err(rate_limit_message(raw, method));
    }
    let (status, text) = parse_http(raw)?;
    if status == 405 || status == 404 {
        return Err(format!(
            "the server does not accept JSON-RPC (HTTP {status}); it is not a node RPC"
        ));
    }
    if status == 413 {
        return Err("the node refused the request because it is too large (HTTP 413)".into());
    }
    let result = rpc_result(&text);
    if status != 200 && result.is_ok() {
        return Err(format!("the node returned HTTP {status}; try again later"));
    }
    if status != 200 && serde_json::from_str::<Value>(text.trim()).is_err() {
        return Err(format!("the node returned HTTP {status}; try again later"));
    }
    result
}

fn read_limited(r: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_RESPONSE {
                    return Err("node response too large".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if raw.is_empty() => return Err(format!("cannot read node response: {e}")),
            // Some TLS servers close the connection without a close_notify.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                if http_status(&raw) == Some(429) {
                    break;
                }
                return Err(format!("cannot read node response: {e}"));
            }
        }
    }
    Ok(raw)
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
    let raw = read_limited(&mut tcp)?;
    rpc_response(&raw, method)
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
    let authority = host;
    let (host, port) = https_authority(authority)?;
    let timeout = Duration::from_secs(15);
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?;
    let mut connected = None;
    let mut last_err = "no address".to_string();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    let mut tcp = connected.ok_or_else(|| format!("cannot connect to {host}: {last_err}"))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let cfg = crate::tls::client_config(None)?;
    let name = rustls::pki_types::ServerName::try_from(host.clone())
        .map_err(|_| "bad node host name".to_string())?;
    let mut conn = rustls::ClientConnection::new(cfg, name).map_err(|e| e.to_string())?;
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(req.as_bytes())
        .map_err(|e| format!("{host}: {e}"))?;
    let raw = read_limited(&mut tls).map_err(|e| format!("{host}: {e}"))?;
    rpc_response(&raw, method)
}

fn https_authority(authority: &str) -> Result<(String, u16), String> {
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '?' | '#' | '\\'))
    {
        return Err("bad https node host".into());
    }
    if let Some(v6) = authority.strip_prefix('[') {
        let (h, rest) = v6.split_once(']').ok_or("bad IPv6 node host")?;
        let port = if rest.is_empty() {
            443
        } else {
            rest.strip_prefix(':')
                .ok_or("bad node port")?
                .parse::<u16>()
                .map_err(|_| "bad node port")?
        };
        return Ok((h.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => Ok((
            h.to_string(),
            p.parse::<u16>().map_err(|_| "bad node port")?,
        )),
        Some(_) => Err("bad https node host".into()),
        None => Ok((authority.to_string(), 443)),
    }
}

impl SendRpc {
    /// Parse a user node URL. Plain HTTP is allowed for loopback only.
    pub fn parse(url: &str) -> Result<Self, String> {
        let url = url.trim();
        if url.len() > 2048 {
            return Err("node URL too long".into());
        }
        if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("node URL must not contain spaces or control characters".into());
        }
        if let Some(rest) = url.strip_prefix("https://") {
            let authority = rest.split('/').next().unwrap_or("");
            https_authority(authority)?;
            if url.contains('#') || url.contains('?') {
                return Err("node URL must not contain a query or fragment".into());
            }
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
        let _call = begin_call();
        match self {
            Self::Loopback(url) => RpcClient::connect(url)
                .map_err(|e| e.to_string())?
                .call(method, params)
                .map_err(|e| {
                    if matches!(&e, bbc_pool_protocol::rpc::RpcError::Protocol(m) if m == "http status 429") {
                        rate_limit_message(b"", method)
                    } else {
                        e.to_string()
                    }
                }),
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
        let _call = begin_call();
        let (status, body) = https_get(&self.base, path)?;
        if status == 429 {
            return Err(rate_limit_message(b"", "explorer"));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn read_request(s: &mut TcpStream) -> Value {
        use std::io::BufRead;
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut r = std::io::BufReader::new(s);
        let mut len = 0;
        loop {
            let mut line = String::new();
            assert_ne!(r.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; len];
        r.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn public_and_custom_node_urls_are_accepted() {
        assert!(matches!(
            SendRpc::parse(DEFAULT_PUBLIC_RPC).unwrap(),
            SendRpc::Https(u) if u == "https://rpc.blazarforce.net/rpc"
        ));
        assert!(matches!(
            SendRpc::parse(DEFAULT_LOCAL_RPC).unwrap(),
            SendRpc::Loopback(_)
        ));
        assert!(SendRpc::parse("https://node.example.com:8443/rpc").is_ok());
        assert_eq!(
            https_authority("node.example.com:8443").unwrap(),
            ("node.example.com".to_string(), 8443)
        );
        assert_eq!(
            https_authority("rpc.blazarforce.net").unwrap(),
            ("rpc.blazarforce.net".to_string(), 443)
        );
        for bad in [
            "http://node.example.com/rpc",
            "https://",
            "https://user@node.example.com/rpc",
            "https://node.example.com:bad/rpc",
            "https://node.example.com/rpc\r\nX-Test: 1",
        ] {
            assert!(SendRpc::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rate_limited_responses_are_clear_and_never_retried() {
        let responses = [
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 6\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 7\r\n\r\nlimited",
            "HTTP/1.1 429 Too Many Requests\r\nTransfer-Encoding: chunked\r\n\r\ntruncated",
        ];
        for use_loopback in [false, true] {
            for method in ["bbc_chainInfo", "bbc_simulate", "bbc_sendRawTransaction"] {
                for response in responses {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    let url = format!("http://{}/rpc", listener.local_addr().unwrap());
                    let server = std::thread::spawn(move || {
                        let (mut s, _) = listener.accept().unwrap();
                        read_request(&mut s);
                        s.write_all(response.as_bytes()).unwrap();
                    });
                    let rpc = if use_loopback {
                        SendRpc::parse(&url).unwrap()
                    } else {
                        SendRpc::Http(url)
                    };
                    let err = rpc.call(method, json!({})).unwrap_err();
                    server.join().unwrap();
                    assert!(err.contains("Too many requests"), "{err}");
                    assert!(err.contains("HTTP 429"), "{err}");
                    if !use_loopback && response.contains("Retry-After") {
                        assert!(err.contains("6 seconds"), "{err}");
                    }
                    if method == "bbc_sendRawTransaction" {
                        assert!(err.contains("check your wallet activity"), "{err}");
                    }
                }
            }
        }
    }

    #[test]
    fn wallet_calls_are_spaced_at_least_150_ms_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/rpc", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut times: Vec<(Instant, Instant)> = Vec::new();
            for _ in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                read_request(&mut s);
                let received = Instant::now();
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
                times.push((received, Instant::now()));
            }
            times
        });
        let rpc = SendRpc::parse(&url).unwrap();
        for _ in 0..3 {
            rpc.call("bbc_chainInfo", json!({})).unwrap();
        }
        let times = server.join().unwrap();
        for pair in times.windows(2) {
            assert!(pair[1].0.duration_since(pair[0].1) >= Duration::from_millis(100));
            assert!(pair[1].0.duration_since(pair[0].0) >= MIN_CALL_GAP);
        }
    }

    #[test]
    fn node_errors_remain_visible() {
        let body =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"insufficient funds"}}"#;
        let raw = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert_eq!(
            rpc_response(raw.as_bytes(), "bbc_simulate").unwrap_err(),
            "rpc error -32000: insufficient funds"
        );
        assert!(
            rpc_response(b"HTTP/1.1 502 Bad Gateway\r\n\r\n<html>", "bbc_chainInfo")
                .unwrap_err()
                .contains("HTTP 502")
        );
    }
}
