//! Minimal loopback JSON-RPC 2.0 client for a local `bbc-node`.
//!
//! Named-params objects, one request per connection, bounded bodies. Mining and write
//! methods are loopback-only on the node; this client refuses non-loopback URLs.

use serde_json::{Value, json};
use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// RPC failures.
#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    /// URL or host policy.
    #[error("{0}")]
    Config(String),
    /// Transport.
    #[error("rpc transport: {0}")]
    Transport(String),
    /// JSON-RPC error object.
    #[error("rpc error {code}: {message}")]
    Method {
        /// Error code.
        code: i64,
        /// Message.
        message: String,
        /// Optional data.
        data: Option<Value>,
    },
    /// Malformed response.
    #[error("rpc protocol: {0}")]
    Protocol(String),
}

/// Parsed `http://host:port/path` endpoint.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// Host header.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Path.
    pub path: String,
    /// Resolved loopback addresses.
    pub addrs: Vec<SocketAddr>,
}

fn is_loopback(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Parse and resolve a loopback HTTP URL.
pub fn parse_loopback_url(url: &str) -> Result<Endpoint, RpcError> {
    if url.len() > 2048 {
        return Err(RpcError::Config("rpc url too long".into()));
    }
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| RpcError::Config("rpc url must start with http://".into()))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/rpc"),
    };
    if authority.contains('@') {
        return Err(RpcError::Config(
            "credentials in rpc url are not supported".into(),
        ));
    }
    let (host, port) = if let Some(r) = authority.strip_prefix('[') {
        let (h, p) = r
            .split_once(']')
            .ok_or_else(|| RpcError::Config("bad IPv6 host".into()))?;
        (h.to_string(), p.strip_prefix(':').unwrap_or(""))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p),
            None => (authority.to_string(), ""),
        }
    };
    if host.is_empty() {
        return Err(RpcError::Config("rpc url has no host".into()));
    }
    let port: u16 = if port.is_empty() {
        80
    } else {
        port.parse()
            .map_err(|_| RpcError::Config("bad rpc port".into()))?
    };
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| RpcError::Transport(e.to_string()))?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|a| !is_loopback(&a.ip())) {
        return Err(RpcError::Config(
            "node RPC is loopback-only; refusing non-loopback address".into(),
        ));
    }
    Ok(Endpoint {
        host,
        port,
        path: path.to_string(),
        addrs,
    })
}

/// Blocking JSON-RPC client.
#[derive(Clone, Debug)]
pub struct RpcClient {
    endpoint: Endpoint,
    timeout: Duration,
}

impl RpcClient {
    /// Connect to a loopback URL.
    pub fn connect(url: &str) -> Result<Self, RpcError> {
        Ok(Self {
            endpoint: parse_loopback_url(url)?,
            timeout: Duration::from_secs(15),
        })
    }

    /// Call `method` with a named-params object.
    pub fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let payload = serde_json::to_vec(&body).map_err(|e| RpcError::Protocol(e.to_string()))?;
        let mut last_err = RpcError::Transport("no address".into());
        for addr in &self.endpoint.addrs {
            match self.call_one(*addr, &payload) {
                Ok(v) => return Ok(v),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn call_one(&self, addr: SocketAddr, payload: &[u8]) -> Result<Value, RpcError> {
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .map_err(|e| RpcError::Transport(e.to_string()))?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|e| RpcError::Transport(e.to_string()))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|e| RpcError::Transport(e.to_string()))?;
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.endpoint.path,
            self.endpoint.host,
            payload.len()
        );
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.write_all(payload))
            .map_err(|e| RpcError::Transport(e.to_string()))?;
        let (head, rest) =
            crate::http::read_head(&mut stream, 512 * 1024).map_err(RpcError::Transport)?;
        if head.status != 200 {
            return Err(RpcError::Protocol(format!("http status {}", head.status)));
        }
        let body = crate::http::read_body(&mut stream, &head, rest, 512 * 1024)
            .map_err(RpcError::Transport)?;
        let text = String::from_utf8_lossy(&body);
        let v: Value =
            serde_json::from_str(text.trim()).map_err(|e| RpcError::Protocol(e.to_string()))?;
        if let Some(err) = v.get("error") {
            return Err(RpcError::Method {
                code: err.get("code").and_then(Value::as_i64).unwrap_or(-1),
                message: err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_string(),
                data: err.get("data").cloned(),
            });
        }
        v.get("result")
            .cloned()
            .ok_or_else(|| RpcError::Protocol("missing result".into()))
    }

    /// `bbc_chainInfo`.
    pub fn chain_info(&self) -> Result<Value, RpcError> {
        self.call("bbc_chainInfo", json!({}))
    }

    /// `bbc_getAccount`.
    pub fn get_account(&self, address: &str) -> Result<Value, RpcError> {
        self.call("bbc_getAccount", json!({ "address": address }))
    }

    /// `bbc_getBalance`.
    pub fn get_balance(&self, address: &str) -> Result<Value, RpcError> {
        self.call("bbc_getBalance", json!({ "address": address }))
    }

    /// `bbc_estimateFee`.
    pub fn estimate_fee(
        &self,
        gas_limit: Option<u64>,
        tx_hex: Option<&str>,
    ) -> Result<Value, RpcError> {
        let mut p = serde_json::Map::new();
        if let Some(g) = gas_limit {
            p.insert("gas_limit".into(), json!(g));
        }
        if let Some(tx) = tx_hex {
            p.insert("tx".into(), json!(tx));
        }
        self.call("bbc_estimateFee", Value::Object(p))
    }

    /// `bbc_simulate`.
    pub fn simulate(&self, tx_hex: &str) -> Result<Value, RpcError> {
        self.call("bbc_simulate", json!({ "tx": tx_hex }))
    }

    /// `bbc_sendRawTransaction`.
    pub fn send_raw(&self, tx_hex: &str) -> Result<Value, RpcError> {
        self.call("bbc_sendRawTransaction", json!({ "tx": tx_hex }))
    }

    /// `bbc_getWork`.
    pub fn get_work(&self, address: &str) -> Result<Value, RpcError> {
        self.call("bbc_getWork", json!({ "address": address }))
    }

    /// `bbc_submitWork`.
    pub fn submit_work(&self, template: &str, nonce: u64, mix: &str) -> Result<Value, RpcError> {
        self.call(
            "bbc_submitWork",
            json!({
                "template": template,
                "nonce": nonce.to_string(),
                "mix": mix,
            }),
        )
    }

    /// `bbc_getReceipt`.
    pub fn get_receipt(&self, txid: &str) -> Result<Value, RpcError> {
        self.call("bbc_getReceipt", json!({ "txid": txid }))
    }

    /// `bbc_getTransaction`.
    pub fn get_transaction(&self, txid: &str) -> Result<Value, RpcError> {
        self.call("bbc_getTransaction", json!({ "txid": txid }))
    }

    /// `bbc_getBlock`.
    pub fn get_block(&self, id_or_height: Value) -> Result<Value, RpcError> {
        self.call("bbc_getBlock", json!({ "id_or_height": id_or_height }))
    }
}

/// Require `ok == true` and `status == "success"` on a simulate result.
pub fn require_simulate_success(sim: &Value) -> Result<(), RpcError> {
    let ok = sim.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let status = sim.get("status").and_then(Value::as_str).unwrap_or("");
    if ok && status == "success" {
        Ok(())
    } else {
        Err(RpcError::Protocol(format!(
            "simulate failed: ok={ok} status={status} error={}",
            sim.get("error").cloned().unwrap_or(Value::Null)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_remote_rpc() {
        assert!(parse_loopback_url("http://8.8.8.8:8645/rpc").is_err());
        assert!(parse_loopback_url("https://127.0.0.1:8645/rpc").is_err());
        assert!(parse_loopback_url("http://127.0.0.1:8645/rpc").is_ok());
    }
}
