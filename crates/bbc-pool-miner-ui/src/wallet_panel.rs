//! Built-in wallet for the pool miner UI.
//!
//! Wallet files are the same BBCKEYS1 keystores the solo miner and the CLI
//! "wallet create" write, made through the pool miner's own wallet code, so the
//! Blazar Wallet extension can import them. There is no recovery phrase (the solo
//! miner has none either): the backup is the encrypted key file, offered for download
//! once after creation.
//!
//! Balances and activity come from the public explorer by default. Sends are signed
//! here, simulated with bbc_simulate, and broadcast only after the user confirms.

use crate::chain::{self, Explorer, SendRpc};
use bbc_pool_miner::amount::{fmt_bbc, parse_bbc};
use bbc_pool_miner::wallet::{self, PreparedSend};
use bbc_pool_protocol::MATURITY_BLOCKS;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Saved wallet network settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WalletNet {
    /// Explorer base URL for balance and history.
    #[serde(default = "default_explorer")]
    pub explorer: String,
    /// Node RPC used to simulate and broadcast sends. Empty: use the public node.
    #[serde(default)]
    pub node: String,
}

fn default_explorer() -> String {
    chain::DEFAULT_EXPLORER.to_string()
}

impl Default for WalletNet {
    fn default() -> Self {
        Self {
            explorer: default_explorer(),
            node: String::new(),
        }
    }
}

struct Pending {
    id: String,
    prepared: PreparedSend,
    rpc: SendRpc,
    created: Instant,
}

struct Backup {
    address: String,
}

/// Wallet state kept by the UI server.
pub struct WalletState {
    data: PathBuf,
    net: Mutex<WalletNet>,
    selected: Mutex<Option<String>>,
    pending: Mutex<Option<Pending>>,
    backup: Mutex<Option<Backup>>,
    gate: Mutex<()>,
    sent: Mutex<HashMap<String, SentTx>>,
    seen_incoming: Mutex<Option<(String, std::collections::HashSet<String>)>>,
}

#[derive(Clone)]
struct SentTx {
    txid: String,
    from: String,
    to: String,
    amount: String,
}

impl WalletState {
    /// Load settings from the data dir.
    pub fn new(data: PathBuf) -> Self {
        let net = std::fs::read(data.join("wallet-net.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<WalletNet>(&b).ok())
            .unwrap_or_default();
        Self {
            data,
            net: Mutex::new(net),
            selected: Mutex::new(None),
            pending: Mutex::new(None),
            backup: Mutex::new(None),
            gate: Mutex::new(()),
            sent: Mutex::new(HashMap::new()),
            seen_incoming: Mutex::new(None),
        }
    }

    fn wallets(&self) -> Vec<String> {
        wallet::list_wallets(&self.data)
    }

    fn current(&self, want: Option<&str>) -> Result<String, String> {
        let list = self.wallets();
        if let Some(w) = want.filter(|w| !w.is_empty()) {
            let c = bbc_pool_miner::validate_payout_address(w)?;
            if list.contains(&c) {
                return Ok(c);
            }
            return Err(format!("no wallet for {c}"));
        }
        if let Some(s) = lk(&self.selected).clone()
            && list.contains(&s)
        {
            return Ok(s);
        }
        list.first()
            .cloned()
            .ok_or_else(|| "no wallet yet; create or import one".to_string())
    }

    fn explorer(&self) -> Explorer {
        Explorer {
            base: lk(&self.net).explorer.clone(),
        }
    }

    /// Node used for sends, and a label for the UI.
    fn send_rpc(&self) -> Result<(SendRpc, String), String> {
        let node = lk(&self.net).node.clone();
        if node.is_empty() {
            Ok((
                SendRpc::parse(chain::DEFAULT_PUBLIC_RPC)?,
                chain::DEFAULT_PUBLIC_RPC.to_string(),
            ))
        } else {
            Ok((SendRpc::parse(&node)?, node))
        }
    }

    /// Summary for the panel.
    pub fn status(&self) -> Value {
        let list = self.wallets();
        let current = self.current(None).ok();
        let net = lk(&self.net).clone();
        let backup = lk(&self.backup).as_ref().map(|b| b.address.clone());
        json!({
            "wallets": list,
            "current": current,
            "explorer": net.explorer,
            "node": if net.node.is_empty() { chain::DEFAULT_PUBLIC_RPC.to_string() } else { net.node.clone() },
            "node_is_default": net.node.is_empty(),
            "default_node": chain::DEFAULT_PUBLIC_RPC,
            "backup_pending": backup,
            "refresh_secs": chain::REFRESH_SECS,
            "recommended_confirmations": MATURITY_BLOCKS,
        })
    }

    /// Create a wallet. Returns the address, file path and the encrypted key file (base64)
    /// for the one-time backup download. Never returns key material in plaintext.
    pub fn create(&self, password: &str, confirm: &str, saved_ack: bool) -> Result<Value, String> {
        if password != confirm {
            return Err("the passwords do not match".into());
        }
        if !saved_ack {
            return Err("confirm that you will save a copy of the encrypted key file".into());
        }
        let _gate = self
            .gate
            .try_lock()
            .map_err(|_| "a wallet is already being created; try again in a moment".to_string())?;
        let (address, file) = wallet::create_wallet_checked(&self.data, password)?;
        let blob = std::fs::read(&file).map_err(|e| format!("read key file: {e}"))?;
        *lk(&self.selected) = Some(address.clone());
        *lk(&self.backup) = Some(Backup {
            address: address.clone(),
        });
        Ok(json!({
            "address": address,
            "file": file.display().to_string(),
            "filename": format!("{address}.keystore"),
            "keystore_b64": b64_encode(&blob),
        }))
    }

    /// The user confirmed the backup was saved. The download is not offered again.
    pub fn backup_saved(&self, address: &str) -> Value {
        let mut b = lk(&self.backup);
        if b.as_ref().is_some_and(|b| b.address == address) {
            *b = None;
        }
        json!({ "ok": true })
    }

    /// Import a keystore (base64) protected by its password.
    pub fn import(&self, keystore_b64: &str, password: &str) -> Result<Value, String> {
        let blob = b64_decode(keystore_b64).ok_or("could not read the key file")?;
        let address = wallet::import_keystore(&self.data, &blob, password)?;
        *lk(&self.selected) = Some(address.clone());
        Ok(json!({ "address": address }))
    }

    /// Select the wallet shown in the panel.
    pub fn select(&self, address: &str) -> Result<Value, String> {
        let c = self.current(Some(address))?;
        *lk(&self.selected) = Some(c);
        Ok(self.status())
    }

    /// Change the node used for sends. Empty restores the public node default.
    pub fn set_node(&self, node: &str) -> Result<Value, String> {
        let node = node.trim();
        if !node.is_empty() {
            SendRpc::parse(node)?;
        }
        let mut net = lk(&self.net);
        net.node = node.to_string();
        let _ = std::fs::write(
            self.data.join("wallet-net.json"),
            serde_json::to_vec_pretty(&*net).unwrap_or_default(),
        );
        drop(net);
        Ok(self.status())
    }

    /// Live balance and recent activity.
    pub fn refresh(&self, address: Option<&str>) -> Result<Value, String> {
        let addr = self.current(address)?;
        let ex = self.explorer();
        let status = ex.status()?;
        let tip = status.get("best_height").and_then(Value::as_u64);
        let need = status
            .get("recommended_confirmations")
            .and_then(Value::as_u64)
            .unwrap_or(MATURITY_BLOCKS);
        let a = ex.address(&addr)?;
        let mut activity = Vec::new();
        let mut incoming_ids = std::collections::HashSet::new();
        if let Some(txs) = a.get("txs").and_then(Value::as_array) {
            for t in txs.iter().take(25) {
                let height = t.get("height").and_then(Value::as_u64);
                let conf = match (tip, height) {
                    (Some(tip), Some(h)) if tip >= h => tip - h + 1,
                    _ => 0,
                };
                let from = t.get("from").and_then(Value::as_str).unwrap_or("");
                let to = t.get("to").and_then(Value::as_str).unwrap_or("");
                let dir = if from == addr && to == addr {
                    "self"
                } else if to == addr {
                    "in"
                } else {
                    "out"
                };
                let txid = t
                    .get("txid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if dir == "in" {
                    incoming_ids.insert(txid.clone());
                }
                activity.push(json!({
                    "txid": txid,
                    "direction": dir,
                    "amount": t.get("amount").cloned().unwrap_or(Value::Null),
                    "action": t.get("action").cloned().unwrap_or(Value::Null),
                    "counterparty": if dir == "in" { from } else { to },
                    "height": height,
                    "confirmations": conf,
                    "needed": need,
                    "state": conf_state(conf, need),
                    "status": t.get("status").cloned().unwrap_or(Value::Null),
                    "explorer": format!("{}/#/tx/{txid}", ex.base.trim_end_matches('/')),
                }));
            }
        }
        // Mining payouts to this address are incoming funds too.
        if let Some(mined) = a.get("recent_mined").and_then(Value::as_array) {
            for m in mined.iter().take(10) {
                let height = m.get("height").and_then(Value::as_u64);
                let conf = match (tip, height) {
                    (Some(tip), Some(h)) if tip >= h => tip - h + 1,
                    _ => 0,
                };
                let id = format!("mined-{}", height.unwrap_or(0));
                incoming_ids.insert(id.clone());
                activity.push(json!({
                    "txid": Value::Null,
                    "id": id,
                    "direction": "mined",
                    "amount": m.get("amount").cloned().unwrap_or(Value::Null),
                    "height": height,
                    "confirmations": conf,
                    "needed": need,
                    "state": conf_state(conf, need),
                    "explorer": format!("{}/#/block/{}", ex.base.trim_end_matches('/'), height.unwrap_or(0)),
                }));
            }
        }
        // Transactions this app sent that the explorer has not indexed yet.
        let sent: Vec<SentTx> = lk(&self.sent)
            .values()
            .filter(|s| s.from == addr)
            .cloned()
            .collect();
        for s in sent {
            let known = activity
                .iter()
                .any(|x| x.get("txid").and_then(Value::as_str) == Some(s.txid.as_str()));
            if known {
                continue;
            }
            let t = ex.tx(&s.txid).ok().flatten();
            let conf = t
                .as_ref()
                .and_then(|t| t.get("confirmations"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            activity.insert(
                0,
                json!({
                    "txid": s.txid,
                    "direction": "out",
                    "amount": s.amount,
                    "counterparty": s.to,
                    "confirmations": conf,
                    "needed": need,
                    "state": conf_state(conf, need),
                    "explorer": format!("{}/#/tx/{}", ex.base.trim_end_matches('/'), s.txid),
                }),
            );
        }
        activity.sort_by(|x, y| {
            let hx = x.get("height").and_then(Value::as_u64).unwrap_or(u64::MAX);
            let hy = y.get("height").and_then(Value::as_u64).unwrap_or(u64::MAX);
            hy.cmp(&hx)
        });
        // New incoming funds since the previous refresh of this address.
        let mut new_incoming = Vec::new();
        {
            let mut seen = lk(&self.seen_incoming);
            match seen.as_mut() {
                Some((prev_addr, ids)) if *prev_addr == addr => {
                    for id in &incoming_ids {
                        if !ids.contains(id) {
                            new_incoming.push(id.clone());
                        }
                    }
                    ids.extend(incoming_ids.iter().cloned());
                }
                _ => {
                    *seen = Some((addr.clone(), incoming_ids));
                }
            }
        }
        let qr = crate::qr::encode(&addr)
            .map(|q| q.to_svg())
            .unwrap_or_default();
        Ok(json!({
            "address": addr,
            "balance": a.get("balance").cloned().unwrap_or(Value::Null),
            "spendable": a.get("spendable").cloned().unwrap_or(Value::Null),
            "locked": a.get("locked").cloned().unwrap_or(Value::Null),
            "height": tip,
            "recommended_confirmations": need,
            "activity": activity,
            "new_incoming": new_incoming,
            "qr_svg": qr,
            "source": ex.base,
        }))
    }

    /// Prepare a send: validate, sign, simulate. Nothing is broadcast.
    pub fn prepare(
        &self,
        from: Option<&str>,
        to: &str,
        amount: &str,
        password: &str,
    ) -> Result<Value, String> {
        let addr = self.current(from)?;
        let (rpc, label) = self.send_rpc()?;
        let prepared = wallet::prepare_send(&rpc, &self.data, Some(&addr), to, amount, password)
            .map_err(|e| {
                if !e.contains("HTTP 429")
                    && (e.contains("cannot reach")
                        || e.contains("transport")
                        || e.contains("connect")
                        || e.contains("cannot resolve")) {
                    format!(
                        "cannot reach the node RPC at {label} ({e}). Try again, or set another node under Node for sending, such as your local node at http://127.0.0.1:8645/rpc."
                    )
                } else {
                    e
                }
            })?;
        let id = crate::server::new_nonce()?;
        let total = prepared.amount.saturating_add(prepared.fee_cap);
        let out = json!({
            "id": id,
            "from": prepared.from,
            "to": prepared.to,
            "amount": fmt_bbc(prepared.amount),
            "fee_cap": fmt_bbc(prepared.fee_cap),
            "total_max": fmt_bbc(total),
            "gas_used": prepared.gas_used,
            "nonce": prepared.nonce,
            "node": label,
            "simulated": true,
        });
        *lk(&self.pending) = Some(Pending {
            id,
            prepared,
            rpc,
            created: Instant::now(),
        });
        Ok(out)
    }

    /// Broadcast a prepared send after the user confirms.
    pub fn confirm(&self, id: &str) -> Result<Value, String> {
        let pending = {
            let mut slot = lk(&self.pending);
            match slot.as_ref() {
                Some(p) if p.id == id => slot.take(),
                _ => {
                    return Err(
                        "this send is no longer waiting for confirmation; prepare it again".into(),
                    );
                }
            }
        };
        let Some(pending) = pending else {
            return Err("nothing to send".into());
        };
        if pending.created.elapsed() > Duration::from_secs(600) {
            return Err("the confirmation expired; prepare the send again".into());
        }
        let txid = wallet::broadcast_prepared(&pending.rpc, &pending.prepared)?;
        let ex = self.explorer();
        lk(&self.sent).insert(
            txid.clone(),
            SentTx {
                txid: txid.clone(),
                from: pending.prepared.from.clone(),
                to: pending.prepared.to.clone(),
                amount: fmt_bbc(pending.prepared.amount),
            },
        );
        Ok(json!({
            "txid": txid,
            "explorer": format!("{}/#/tx/{txid}", ex.base.trim_end_matches('/')),
            "confirmations": 0,
            "needed": MATURITY_BLOCKS,
            "state": "Pending",
        }))
    }

    /// Drop a prepared send.
    pub fn cancel(&self, id: &str) -> Value {
        let mut p = lk(&self.pending);
        if p.as_ref().is_some_and(|p| p.id == id) {
            *p = None;
        }
        json!({ "ok": true })
    }

    /// Confirmation status of one transaction.
    pub fn tx_status(&self, txid: &str) -> Result<Value, String> {
        if txid.len() != 64 || !txid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("bad txid".into());
        }
        let ex = self.explorer();
        let need = ex
            .status()
            .ok()
            .and_then(|s| s.get("recommended_confirmations").and_then(Value::as_u64))
            .unwrap_or(MATURITY_BLOCKS);
        let t = ex.tx(txid)?;
        let conf = t
            .as_ref()
            .and_then(|t| t.get("confirmations"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(json!({
            "txid": txid,
            "found": t.is_some(),
            "confirmations": conf,
            "needed": need,
            "state": conf_state(conf, need),
            "explorer": format!("{}/#/tx/{txid}", ex.base.trim_end_matches('/')),
        }))
    }
}

fn conf_state(conf: u64, need: u64) -> &'static str {
    if conf >= need { "Confirmed" } else { "Pending" }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64.
pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Decode standard base64.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        let v = B64.iter().position(|&x| x == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

#[allow(dead_code)]
fn _unused(_: &Path, _: fn(&str) -> Result<u128, String>) {
    let _ = parse_bbc;
}

#[cfg(test)]
mod node_tests {
    use super::*;

    #[test]
    fn wallet_defaults_to_public_node_and_persists_overrides() {
        let dir = std::env::temp_dir().join(format!(
            "bbc-wallet-node-{}-{}",
            std::process::id(),
            crate::server::new_nonce().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let w = WalletState::new(dir.clone());
        assert_eq!(w.status()["node"], "https://rpc.blazarforce.net/rpc");
        assert_eq!(w.status()["node_is_default"], true);
        for custom in ["http://127.0.0.1:8645/rpc", "https://node.example.com/rpc"] {
            w.set_node(custom).unwrap();
            let again = WalletState::new(dir.clone());
            assert_eq!(again.status()["node"], custom);
            assert_eq!(again.status()["node_is_default"], false);
            assert_eq!(again.send_rpc().unwrap().1, custom);
        }
        assert!(w.set_node("http://node.example.com/rpc").is_err());
        w.set_node("").unwrap();
        let again = WalletState::new(dir.clone());
        assert_eq!(again.status()["node"], "https://rpc.blazarforce.net/rpc");
        assert_eq!(again.status()["explorer"], chain::DEFAULT_EXPLORER);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
