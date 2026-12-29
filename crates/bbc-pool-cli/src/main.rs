//! Offline transaction builder for beta mainnet. Keys are read from files only.
//! Default is dry-run; `--broadcast` is required to call `bbc_sendRawTransaction`.
//! `--dry-run` and `--broadcast` are mutually exclusive.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod keys;
mod txbuild;

use bbc_pool_protocol::payout::{Payout, aggregate_payouts, encode_distribute, total_amount};
use bbc_pool_protocol::rpc::{RpcClient, require_simulate_success};
use bbc_pool_protocol::{
    MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, canonical_mainnet, decode_mainnet, encode_mainnet,
    is_zero_address,
};
use bbc_types::Hash32;
use clap::{Parser, Subcommand};
use serde_json::Value;
use std::path::PathBuf;
use txbuild::{build_call, build_deploy, code_hash, contract_address, parse_genesis, sign_tx};

#[derive(Parser, Debug)]
#[command(
    name = "bbc-pool-cli",
    about = "BBC pool deploy and payout (beta mainnet)"
)]
struct Cli {
    /// Loopback node JSON-RPC URL.
    #[arg(long, default_value = "http://127.0.0.1:8645/rpc", global = true)]
    rpc: String,
    /// Path to a 32-byte seed file (raw or 64 hex digits). Never pass a key on argv.
    #[arg(long, global = true)]
    key_file: Option<PathBuf>,
    /// Encrypted BBCKEYS1 keystore. Alternative to `--key-file`.
    #[arg(long, global = true)]
    keystore: Option<PathBuf>,
    /// Password file for `--keystore` (mode 0600). Never pass a password on argv.
    #[arg(long, global = true)]
    password_file: Option<PathBuf>,
    /// Simulate only. Conflicts with `--broadcast`. Default when neither flag is set.
    #[arg(long, global = true, conflicts_with = "broadcast")]
    dry_run: bool,
    /// Broadcast via bbc_sendRawTransaction. Required to leave dry-run.
    #[arg(long, global = true, conflicts_with = "dry_run")]
    broadcast: bool,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print the bbc1 address for --key-file or --keystore.
    Address,
    /// Create a new encrypted BBCKEYS1 payout keystore.
    KeystoreCreate {
        /// Output keystore path.
        #[arg(long)]
        out: PathBuf,
        /// Password file (mode 0600). Never pass a password on argv.
        #[arg(long)]
        password_file: PathBuf,
    },
    /// Deploy the payout contract.
    Deploy {
        /// Wasm file.
        #[arg(long)]
        wasm: PathBuf,
        /// 32-byte salt as 64 hex digits.
        #[arg(long)]
        salt: String,
        /// Gas limit.
        #[arg(long, default_value_t = 8_000_000)]
        gas_limit: u64,
    },
    /// Call distribute on a deployed contract.
    Payout {
        /// Contract bbc1 address.
        #[arg(long)]
        contract: String,
        /// Batch id.
        #[arg(long)]
        batch_id: u64,
        /// JSON file: `[{"address":"bbc1…","amount":"<base units>"}]`.
        #[arg(long)]
        payouts: PathBuf,
        /// Gas limit.
        #[arg(long, default_value_t = 20_000_000)]
        gas_limit: u64,
    },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    if cli.dry_run && cli.broadcast {
        return Err("--dry-run and --broadcast are mutually exclusive".into());
    }
    let live = cli.broadcast;
    if live {
        eprintln!(
            "broadcast enabled: bbc_sendRawTransaction will be called after a successful simulate"
        );
    }
    if let Command::KeystoreCreate { out, password_file } = &cli.cmd {
        keys::create_keystore(out, password_file)?;
        let kp = keys::load_keystore(out, password_file)?;
        println!("{}", encode_mainnet(&bbc_sdk::sign::address(&kp)));
        return Ok(());
    }
    let kp = load_cli_key(&cli)?;
    match cli.cmd {
        Command::Address => {
            let addr = bbc_sdk::sign::address(&kp);
            println!("{}", encode_mainnet(&addr));
            Ok(())
        }
        Command::KeystoreCreate { .. } => Ok(()),
        Command::Deploy {
            wasm,
            salt,
            gas_limit,
        } => {
            let code = std::fs::read(&wasm).map_err(|e| format!("read wasm: {e}"))?;
            if code.len() > 192 * 1024 {
                return Err("wasm exceeds 192 KiB".into());
            }
            let salt = parse_b32(&salt)?;
            deploy(&cli.rpc, &kp, &code, salt, gas_limit, live)
        }
        Command::Payout {
            contract,
            batch_id,
            payouts,
            gas_limit,
        } => {
            let contract = decode_mainnet(&contract).map_err(|e| e.to_string())?;
            if is_zero_address(&contract) {
                return Err("contract must not be the zero address".into());
            }
            let list = load_payouts(&payouts, &contract)?;
            payout(&cli.rpc, &kp, contract, batch_id, &list, gas_limit, live)
        }
    }
}

fn load_cli_key(cli: &Cli) -> Result<bbc_crypto::sig::signing::MlDsa65Keypair, String> {
    match (&cli.key_file, &cli.keystore) {
        (Some(_), Some(_)) => Err("set --key-file or --keystore, not both".into()),
        (Some(path), None) => keys::load_keypair(path),
        (None, Some(path)) => {
            let pw = cli
                .password_file
                .as_deref()
                .ok_or("--keystore needs --password-file")?;
            keys::load_keystore(path, pw)
        }
        (None, None) => Err("--key-file or --keystore is required".into()),
    }
}

fn parse_b32(s: &str) -> Result<[u8; 32], String> {
    let h = s.strip_prefix("0x").unwrap_or(s);
    let bytes = hex::decode(h).map_err(|e| format!("salt hex: {e}"))?;
    bytes
        .try_into()
        .map_err(|_| "salt must be 32 bytes".to_string())
}

fn load_payouts(path: &PathBuf, contract: &bbc_crypto::Address) -> Result<Vec<Payout>, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read payouts: {e}"))?;
    let v: Value = serde_json::from_str(&raw).map_err(|e| format!("payouts json: {e}"))?;
    let arr = v.as_array().ok_or("payouts must be a JSON array")?;
    let mut out = Vec::new();
    for item in arr {
        let addr = item
            .get("address")
            .and_then(Value::as_str)
            .ok_or("payout.address")?;
        let amount = item
            .get("amount")
            .and_then(Value::as_str)
            .ok_or("payout.amount must be a decimal string")?;
        let (to, _) = canonical_mainnet(addr).map_err(|e| e.to_string())?;
        if is_zero_address(&to) {
            return Err("payout recipient must not be the zero address".into());
        }
        if to == *contract {
            return Err("payout recipient must not be the payout contract".into());
        }
        out.push(Payout {
            to,
            amount: amount.parse().map_err(|_| "bad amount")?,
        });
    }
    aggregate_payouts(&out).map_err(|e| e.to_string())
}

fn verify_mainnet(info: &Value) -> Result<(u64, Hash32), String> {
    let chain_id = info
        .get("chain_id")
        .and_then(Value::as_u64)
        .ok_or("chainInfo.chain_id")?;
    if chain_id != u64::from(MAINNET_CHAIN_ID) {
        return Err(format!(
            "node chain_id {chain_id:#x} is not beta mainnet {MAINNET_CHAIN_ID:#x}"
        ));
    }
    let genesis = info
        .get("genesis_id")
        .and_then(Value::as_str)
        .ok_or("chainInfo.genesis_id")?;
    if genesis != MAINNET_GENESIS_ID {
        return Err("node genesis_id does not match pinned mainnet genesis".into());
    }
    let height = info
        .get("best_height")
        .and_then(Value::as_u64)
        .ok_or("chainInfo.best_height")?;
    Ok((height, parse_genesis(genesis)?))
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

fn account_nonce_and_pk(acct: &Value) -> Result<(u64, bool), String> {
    let nonce = acct
        .get("next_nonce")
        .and_then(Value::as_u64)
        .ok_or("account.next_nonce")?;
    let include_pk = acct.get("key_scheme").map(Value::is_null).unwrap_or(true);
    Ok((nonce, include_pk))
}

fn report_sim(sim: &Value) -> Result<(), String> {
    require_simulate_success(sim).map_err(|e| e.to_string())?;
    println!(
        "simulate ok status={} gas_used={} storage_deposit_needed={}",
        sim.get("status").and_then(Value::as_str).unwrap_or(""),
        sim.get("gas_used").and_then(Value::as_u64).unwrap_or(0),
        sim.get("storage_deposit_needed")
            .and_then(Value::as_str)
            .unwrap_or("?")
    );
    Ok(())
}

fn maybe_broadcast(rpc: &RpcClient, hex_tx: &str, live: bool) -> Result<(), String> {
    if !live {
        println!("dry-run: not broadcasting (pass --broadcast to submit)");
        return Ok(());
    }
    let res = rpc.send_raw(hex_tx).map_err(|e| e.to_string())?;
    println!(
        "broadcast txid={}",
        res.get("txid").and_then(Value::as_str).unwrap_or("?")
    );
    Ok(())
}

fn deploy(
    rpc_url: &str,
    kp: &bbc_crypto::sig::signing::MlDsa65Keypair,
    code: &[u8],
    salt: [u8; 32],
    gas_limit: u64,
    live: bool,
) -> Result<(), String> {
    let rpc = RpcClient::connect(rpc_url).map_err(|e| e.to_string())?;
    let info = rpc.chain_info().map_err(|e| e.to_string())?;
    let (height, genesis) = verify_mainnet(&info)?;
    let sender = bbc_sdk::sign::address(kp);
    let sender_b32 = encode_mainnet(&sender);
    let acct = rpc.get_account(&sender_b32).map_err(|e| e.to_string())?;
    let (nonce, include_pk) = account_nonce_and_pk(&acct)?;
    let est = rpc
        .estimate_fee(Some(gas_limit), None)
        .map_err(|e| e.to_string())?;
    let (max_fee, tip) = fees_from(&est)?;
    let deposit_per: u128 = est
        .get("storage_deposit_per_byte")
        .and_then(Value::as_str)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let max_deposit = deposit_per
        .saturating_mul(code.len() as u128)
        .saturating_mul(2);
    let hash = code_hash(code);
    let addr = contract_address(&sender, &salt, &hash);
    println!("code_hash={}", hash.to_hex());
    println!("contract_address={}", encode_mainnet(&addr));
    let body = build_deploy(
        sender,
        nonce,
        height.saturating_add(120),
        gas_limit,
        max_fee,
        tip,
        code.to_vec(),
        salt,
        max_deposit,
    );
    let mut signed = sign_tx(kp, body, &genesis, include_pk)?;
    let mut hex_tx = hex::encode(bbc_types::encode::Canonical::to_canonical_bytes(&signed));
    if let Ok(est_tx) = rpc.estimate_fee(None, Some(&hex_tx))
        && let Some(needed) = est_tx
            .get("storage_deposit_needed")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u128>().ok())
        && needed > max_deposit
    {
        let body = build_deploy(
            sender,
            nonce,
            height.saturating_add(120),
            gas_limit,
            max_fee,
            tip,
            code.to_vec(),
            salt,
            needed,
        );
        signed = sign_tx(kp, body, &genesis, include_pk)?;
        hex_tx = hex::encode(bbc_types::encode::Canonical::to_canonical_bytes(&signed));
    }
    let sim = rpc.simulate(&hex_tx).map_err(|e| e.to_string())?;
    report_sim(&sim)?;
    maybe_broadcast(&rpc, &hex_tx, live)
}

fn payout(
    rpc_url: &str,
    kp: &bbc_crypto::sig::signing::MlDsa65Keypair,
    contract: bbc_crypto::Address,
    batch_id: u64,
    list: &[Payout],
    gas_limit: u64,
    live: bool,
) -> Result<(), String> {
    let rpc = RpcClient::connect(rpc_url).map_err(|e| e.to_string())?;
    let info = rpc.chain_info().map_err(|e| e.to_string())?;
    let (height, genesis) = verify_mainnet(&info)?;
    let sender = bbc_sdk::sign::address(kp);
    let acct = rpc
        .get_account(&encode_mainnet(&sender))
        .map_err(|e| e.to_string())?;
    let (nonce, include_pk) = account_nonce_and_pk(&acct)?;
    let est = rpc
        .estimate_fee(Some(gas_limit), None)
        .map_err(|e| e.to_string())?;
    let (max_fee, tip) = fees_from(&est)?;
    let list = aggregate_payouts(list).map_err(|e| e.to_string())?;
    let args = encode_distribute(batch_id, &list).map_err(|e| e.to_string())?;
    let value = total_amount(&list).map_err(|e| e.to_string())?;
    let body = build_call(
        sender,
        nonce,
        height.saturating_add(120),
        gas_limit,
        max_fee,
        tip,
        contract,
        value,
        b"distribute".to_vec(),
        args,
        0,
    );
    let signed = sign_tx(kp, body, &genesis, include_pk)?;
    let hex_tx = hex::encode(bbc_types::encode::Canonical::to_canonical_bytes(&signed));
    let sim = rpc.simulate(&hex_tx).map_err(|e| e.to_string())?;
    report_sim(&sim)?;
    maybe_broadcast(&rpc, &hex_tx, live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn dry_run_and_broadcast_conflict() {
        let err = Cli::try_parse_from(["bbc-pool-cli", "--dry-run", "--broadcast", "address"]);
        assert!(err.is_err());
    }

    #[test]
    fn default_is_not_live() {
        let cli = Cli::try_parse_from(["bbc-pool-cli", "address"]).unwrap();
        assert!(!cli.broadcast);
        assert!(!cli.dry_run);
    }
}
