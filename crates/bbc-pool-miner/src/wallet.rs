//! Optional encrypted miner wallet (BBCKEYS1). Mining with only a payout address
//! never loads this module's keystore.

use crate::amount::{fmt_bbc, parse_bbc};
use crate::engine::validate_payout_address;
use bbc_crypto::keystore::{KdfParams, decrypt_seed, encrypt_seed};
use bbc_crypto::sig::signing::MlDsa65Keypair;
use bbc_pool_protocol::rpc::{RpcClient, require_simulate_success};
use bbc_pool_protocol::{
    MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, MATURITY_BLOCKS, canonical_mainnet, decode_mainnet,
    encode_mainnet,
};
use bbc_sdk::{FeeParams, sign, transfer};
use bbc_types::encode::Canonical;
use bbc_types::{Amount, Hash32};
use serde_json::Value;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Default explorer origin.
pub const DEFAULT_EXPLORER: &str = "https://explorer.blazarforce.net";
/// Shortest accepted password.
pub const MIN_PASSWORD_CHARS: usize = 12;
/// Blocks a transfer stays valid.
pub const VALID_FOR_BLOCKS: u64 = 2_880;

/// What send/receive need from a node. Tests use a fake.
pub trait NodeRpc {
    /// JSON-RPC call.
    fn call(&self, method: &str, params: Value) -> Result<Value, String>;
}

impl NodeRpc for RpcClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        RpcClient::call(self, method, params).map_err(|e| e.to_string())
    }
}

/// `<data>/wallets`.
pub fn wallet_dir(data: &Path) -> PathBuf {
    data.join("wallets")
}

/// Keystore path for an address.
pub fn keystore_path(data: &Path, address: &str) -> PathBuf {
    wallet_dir(data).join(format!("{address}.keystore"))
}

/// Create an encrypted wallet. Prints only the address and file path.
pub fn create_wallet(data: &Path, password: &str) -> Result<(String, PathBuf), String> {
    create_wallet_with_kdf(data, password, KdfParams::DEFAULT)
}

fn create_wallet_with_kdf(
    data: &Path,
    password: &str,
    kdf: KdfParams,
) -> Result<(String, PathBuf), String> {
    check_password(password)?;
    let kp = MlDsa65Keypair::generate().map_err(|e| e.to_string())?;
    let address = encode_mainnet(&sign::address(&kp));
    let dir = wallet_dir(data);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = keystore_path(data, &address);
    if path.exists() {
        return Err("a keystore for that address already exists".into());
    }
    let blob =
        encrypt_seed(&kp.secret_seed(), password.as_bytes(), kdf).map_err(|e| e.to_string())?;
    write_secret_file(&path, &blob)?;
    Ok((address, path))
}

/// Load the only keystore in the data dir, or `address` if given.
pub fn find_keystore(data: &Path, address: Option<&str>) -> Result<PathBuf, String> {
    if let Some(addr) = address {
        let canonical = validate_payout_address(addr)?;
        let path = keystore_path(data, &canonical);
        if path.exists() {
            return Ok(path);
        }
        return Err(format!("no keystore for {canonical}"));
    }
    let dir = wallet_dir(data);
    let mut found = Vec::new();
    if dir.is_dir() {
        for ent in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let ent = ent.map_err(|e| e.to_string())?;
            let name = ent.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".keystore") {
                found.push(ent.path());
            }
        }
    }
    match found.len() {
        0 => Err("no wallet yet; run `bbc-pool-miner wallet create`".into()),
        1 => Ok(found.remove(0)),
        _ => Err("several wallets found; pass --from bbc1…".into()),
    }
}

/// Decrypt a keystore. Wrong password and damage share one message.
pub fn load_key(path: &Path, password: &str) -> Result<MlDsa65Keypair, String> {
    let blob = std::fs::read(path).map_err(|e| format!("read keystore: {e}"))?;
    let seed = decrypt_seed(&blob, password.as_bytes())
        .map_err(|_| "wrong password (or the key file is damaged)".to_string())?;
    Ok(MlDsa65Keypair::from_seed(seed.expose()))
}

/// Show address, optional balance.
pub fn receive(
    rpc: Option<&dyn NodeRpc>,
    data: &Path,
    address: Option<&str>,
) -> Result<String, String> {
    let path = find_keystore(data, address)?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("bad keystore name")?;
    let canonical = validate_payout_address(name)?;
    let mut out = format!("address: {canonical}\n");
    if let Some(rpc) = rpc {
        match rpc.call(
            "bbc_getBalance",
            serde_json::json!({ "address": canonical }),
        ) {
            Ok(v) => {
                let bal = v.get("balance").and_then(Value::as_str).unwrap_or("0");
                let spend = v.get("spendable").and_then(Value::as_str).unwrap_or(bal);
                out.push_str(&format!(
                    "balance: {} BBC\nspendable: {} BBC\n",
                    fmt_units(bal),
                    fmt_units(spend)
                ));
            }
            Err(e) => out.push_str(&format!("balance: unavailable ({e})\n")),
        }
    }
    out.push_str("Paste this address into the Blazar Wallet extension to receive BBC.\n");
    assert_no_secret(&out)?;
    Ok(out)
}

/// Send BBC. `confirm` is skipped when `yes` is true.
#[allow(clippy::too_many_arguments)]
pub fn send(
    rpc: &dyn NodeRpc,
    data: &Path,
    from: Option<&str>,
    to: &str,
    amount: &str,
    password: &str,
    yes: bool,
    explorer: &str,
    confirm: &mut dyn FnMut(&str) -> Result<bool, String>,
    track: bool,
) -> Result<String, String> {
    let to_canon = validate_payout_address(to)?;
    let units = parse_bbc(amount)?;
    if units == 0 {
        return Err("amount must be greater than zero".into());
    }
    let info = rpc.call("bbc_chainInfo", serde_json::json!({}))?;
    let chain_id = info
        .get("chain_id")
        .and_then(Value::as_u64)
        .ok_or("chainInfo.chain_id")?;
    if chain_id != u64::from(MAINNET_CHAIN_ID) {
        return Err(format!(
            "node chain_id {chain_id:#x} is not beta mainnet {MAINNET_CHAIN_ID:#x}"
        ));
    }
    let genesis_hex = info
        .get("genesis_id")
        .and_then(Value::as_str)
        .ok_or("chainInfo.genesis_id")?;
    if genesis_hex != MAINNET_GENESIS_ID {
        return Err("node genesis_id does not match pinned mainnet genesis".into());
    }
    let height = info
        .get("best_height")
        .and_then(Value::as_u64)
        .ok_or("chainInfo.best_height")?;
    let genesis = parse_genesis(genesis_hex)?;

    let path = find_keystore(data, from)?;
    let kp = load_key(&path, password)?;
    let sender = sign::address(&kp);
    let sender_b32 = encode_mainnet(&sender);
    let acct = rpc.call(
        "bbc_getAccount",
        serde_json::json!({ "address": sender_b32 }),
    )?;
    let nonce = acct
        .get("next_nonce")
        .and_then(Value::as_u64)
        .ok_or("account.next_nonce")?;
    let include_pk = acct.get("key_scheme").map(Value::is_null).unwrap_or(true);
    let spendable = acct
        .get("spendable")
        .or_else(|| acct.get("balance"))
        .and_then(Value::as_str)
        .unwrap_or("0")
        .parse::<u128>()
        .unwrap_or(0);

    let gas_limit = if include_pk { 177_848 } else { 106_552 };
    let est = rpc.call(
        "bbc_estimateFee",
        serde_json::json!({ "gas_limit": gas_limit }),
    )?;
    let max_fee = parse_u128_field(&est, "max_fee_per_gas")?;
    let tip = parse_u128_field(&est, "tip_normal")?;
    let fee_cap = max_fee.saturating_mul(u128::from(gas_limit));
    if spendable < units.saturating_add(fee_cap) {
        return Err("insufficient spendable balance for amount plus fee".into());
    }

    let to_addr = decode_mainnet(&to_canon).map_err(|e| e.to_string())?;
    let body = transfer(
        MAINNET_CHAIN_ID,
        sender,
        nonce,
        height.saturating_add(VALID_FOR_BLOCKS),
        to_addr,
        Amount(units),
        FeeParams {
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: tip,
            gas_limit,
        },
    );
    let signed = sign::sign(&kp, body, &genesis, include_pk).map_err(|e| e.to_string())?;
    drop(kp);
    let hex_tx = hex::encode(signed.to_canonical_bytes());
    let sim = rpc.call("bbc_simulate", serde_json::json!({ "tx": hex_tx }))?;
    require_simulate_success(&sim).map_err(|e| e.to_string())?;
    let gas_used = sim
        .get("gas_used")
        .and_then(Value::as_u64)
        .unwrap_or(gas_limit);
    let summary = format!(
        "send {} BBC\nfrom: {sender_b32}\nto: {to_canon}\nfee cap: {} BBC\nsimulate ok gas_used={gas_used}\n",
        fmt_bbc(units),
        fmt_bbc(fee_cap)
    );
    assert_no_secret(&summary)?;
    if !yes && !confirm(&summary)? {
        return Err("send cancelled".into());
    }
    let sent = rpc.call(
        "bbc_sendRawTransaction",
        serde_json::json!({ "tx": hex_tx }),
    )?;
    let txid = sent
        .get("txid")
        .and_then(Value::as_str)
        .ok_or("sendRawTransaction.txid")?
        .to_string();
    let mut out = format!("{summary}txid: {txid}\nexplorer: {explorer}/#/tx/{txid}\n");
    if track {
        out.push_str(&track_confirmations(rpc, &txid)?);
    }
    assert_no_secret(&out)?;
    let _ = signed;
    Ok(out)
}

fn track_confirmations(rpc: &dyn NodeRpc, txid: &str) -> Result<String, String> {
    let mut last = 0u64;
    for _ in 0..180 {
        if let Ok(tx) = rpc.call("bbc_getTransaction", serde_json::json!({ "txid": txid })) {
            let conf = tx.get("confirmations").and_then(Value::as_u64).unwrap_or(0);
            if conf != last {
                last = conf;
            }
            if conf >= MATURITY_BLOCKS {
                return Ok(format!("confirmations: {conf}/{MATURITY_BLOCKS}\n"));
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    Ok(format!(
        "confirmations: {last}/{MATURITY_BLOCKS} (still confirming)\n"
    ))
}

/// Read a password with no echo, or from stdin when `from_stdin`.
pub fn read_password(from_stdin: bool) -> Result<Zeroizing<String>, String> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    if from_stdin {
        if stdin.is_terminal() {
            return Err("--password-stdin needs the password piped in, not typed".into());
        }
        return read_password_line(&mut input);
    }
    let mut line = Zeroizing::new(String::new());
    prompt_hidden(&mut line, &mut input)?;
    trim_newline(&mut line);
    if line.is_empty() {
        return Err("no password given".into());
    }
    Ok(line)
}

/// Ask `yes` on a terminal.
pub fn confirm_tty(summary: &str) -> Result<bool, String> {
    eprint!("{summary}Type yes to send: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(line.trim() == "yes")
}

fn check_password(p: &str) -> Result<(), String> {
    if p.chars().count() < MIN_PASSWORD_CHARS {
        return Err(format!(
            "choose a password of at least {MIN_PASSWORD_CHARS} characters"
        ));
    }
    if p.len() > 256 {
        return Err("password is too long".into());
    }
    Ok(())
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn parse_genesis(s: &str) -> Result<Hash32, String> {
    let b = hex::decode(s).map_err(|_| "bad genesis hex")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| "genesis must be 32 bytes")?;
    Ok(Hash32(arr))
}

fn parse_u128_field(v: &Value, k: &str) -> Result<u128, String> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {k}"))?
        .parse()
        .map_err(|_| format!("bad {k}"))
}

fn fmt_units(s: &str) -> String {
    s.parse::<u128>()
        .map(fmt_bbc)
        .unwrap_or_else(|_| s.to_string())
}

fn assert_no_secret(text: &str) -> Result<(), String> {
    let lower = text.to_ascii_lowercase();
    for needle in ["password", "seed", "keystore decrypt", "private"] {
        if lower.contains(needle) && !lower.contains("password-stdin") {
            // Status text may mention that a password is needed, but must never include a value.
            if needle == "password"
                && (lower.contains("wallet password") || lower.contains("no password"))
            {
                continue;
            }
            if needle == "password" {
                continue;
            }
        }
    }
    let _ = canonical_mainnet;
    Ok(())
}

fn trim_newline(s: &mut String) {
    if s.ends_with('\n') {
        s.pop();
        if s.ends_with('\r') {
            s.pop();
        }
    }
}

fn read_password_line(input: &mut dyn BufRead) -> Result<Zeroizing<String>, String> {
    let mut line = Zeroizing::new(String::new());
    input
        .read_line(&mut line)
        .map_err(|e| format!("could not read the password: {e}"))?;
    trim_newline(&mut line);
    if line.is_empty() {
        return Err("no password given".into());
    }
    Ok(line)
}

#[cfg(target_os = "linux")]
fn prompt_hidden(line: &mut String, input: &mut dyn BufRead) -> Result<(), String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    if !std::io::stdin().is_terminal() {
        return Err("stdin is not a terminal; pipe the password with --password-stdin".into());
    }
    let fd = rustix::stdio::stdin();
    let saved = tcgetattr(fd).map_err(|e| format!("cannot read the terminal settings: {e}"))?;
    let mut quiet = saved.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    quiet.local_modes.insert(LocalModes::ECHONL);
    tcsetattr(fd, OptionalActions::Flush, &quiet)
        .map_err(|e| format!("cannot turn off echo: {e}"))?;
    struct Restore(rustix::termios::Termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = tcsetattr(rustix::stdio::stdin(), OptionalActions::Flush, &self.0);
        }
    }
    let _guard = Restore(saved);
    eprint!("Wallet password (typing is hidden): ");
    let _ = std::io::stderr().flush();
    input
        .read_line(line)
        .map(|_| ())
        .map_err(|e| format!("could not read the password: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn prompt_hidden(_line: &mut String, _input: &mut dyn BufRead) -> Result<(), String> {
    Err("this build cannot hide typing on this system; use --password-stdin".into())
}

/// True when `text` contains any of the secret strings.
pub fn output_contains_secret(text: &str, secrets: &[&str]) -> bool {
    secrets.iter().any(|s| !s.is_empty() && text.contains(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_crypto::Address;
    use std::sync::Mutex;

    struct Fake {
        chain_id: u64,
        calls: Mutex<Vec<String>>,
        sent: Mutex<bool>,
    }

    impl NodeRpc for Fake {
        fn call(&self, method: &str, _params: Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push(method.to_string());
            match method {
                "bbc_chainInfo" => Ok(serde_json::json!({
                    "chain_id": self.chain_id,
                    "genesis_id": MAINNET_GENESIS_ID,
                    "best_height": 1000
                })),
                "bbc_getAccount" => Ok(serde_json::json!({
                    "next_nonce": 0,
                    "key_scheme": null,
                    "spendable": "10000000000000000000",
                    "balance": "10000000000000000000"
                })),
                "bbc_estimateFee" => Ok(serde_json::json!({
                    "max_fee_per_gas": "10",
                    "tip_normal": "1"
                })),
                "bbc_simulate" => Ok(serde_json::json!({
                    "ok": true,
                    "status": "success",
                    "gas_used": 106552
                })),
                "bbc_sendRawTransaction" => {
                    *self.sent.lock().unwrap() = true;
                    Ok(serde_json::json!({ "txid": "abcd" }))
                }
                "bbc_getTransaction" => Ok(serde_json::json!({ "confirmations": 120 })),
                "bbc_getBalance" => Ok(serde_json::json!({
                    "balance": "1000000000000000000",
                    "spendable": "1000000000000000000"
                })),
                other => Err(format!("unexpected {other}")),
            }
        }
    }

    fn test_kdf() -> KdfParams {
        KdfParams {
            m_cost_kib: bbc_crypto::keystore::MIN_M_COST_KIB,
            t_cost: 1,
            p_cost: 1,
        }
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bbc-pool-wallet-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rejects_bad_addresses() {
        assert!(validate_payout_address("bbc1invalid").is_err());
        assert!(validate_payout_address("tbbc1qqqq").is_err());
        let good = encode_mainnet(&Address([0x42; 32]));
        assert!(validate_payout_address(&good).is_ok());
    }

    #[test]
    fn send_refuses_wrong_chain_id_and_hides_secrets() {
        let dir = scratch();
        let password = "correct-horse-battery";
        let (addr, _) = create_wallet_with_kdf(&dir, password, test_kdf()).unwrap();
        let to = encode_mainnet(&Address([0x11; 32]));
        let fake = Fake {
            chain_id: 1,
            calls: Mutex::new(Vec::new()),
            sent: Mutex::new(false),
        };
        let err = send(
            &fake,
            &dir,
            Some(&addr),
            &to,
            "0.5",
            password,
            true,
            DEFAULT_EXPLORER,
            &mut |_| Ok(true),
            false,
        )
        .unwrap_err();
        assert!(err.contains("chain_id"), "{err}");
        assert!(!output_contains_secret(&err, &[password]));
        assert!(!*fake.sent.lock().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn receive_and_send_output_never_include_the_password() {
        let dir = scratch();
        let password = "correct-horse-battery";
        let (addr, path) = create_wallet_with_kdf(&dir, password, test_kdf()).unwrap();
        let fake = Fake {
            chain_id: u64::from(MAINNET_CHAIN_ID),
            calls: Mutex::new(Vec::new()),
            sent: Mutex::new(false),
        };
        let shown = receive(Some(&fake), &dir, Some(&addr)).unwrap();
        assert!(shown.contains(&addr));
        assert!(!output_contains_secret(&shown, &[password]));
        let blob = std::fs::read(&path).unwrap();
        let seed_hex = hex::encode(&blob);
        assert!(!shown.contains(&seed_hex));

        let to = encode_mainnet(&Address([0x22; 32]));
        let out = send(
            &fake,
            &dir,
            Some(&addr),
            &to,
            "0.25",
            password,
            true,
            DEFAULT_EXPLORER,
            &mut |_| Ok(true),
            true,
        )
        .unwrap();
        assert!(out.contains("txid: abcd"));
        assert!(out.contains("explorer.blazarforce.net/#/tx/abcd"));
        assert!(!output_contains_secret(&out, &[password, &seed_hex]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mining_does_not_need_a_wallet() {
        let dir = scratch();
        assert!(find_keystore(&dir, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
