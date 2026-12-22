//! Fetch and check `bbc_getWork` templates without thrashing the node's 64-entry cache.
//!
//! The pool requests work only when the tip height changes (SSE head or poll fallback),
//! then reuses that template until the next head.

use bbc_crypto::Hash32;
use bbc_crypto::hash::merkle_root_from_first;
use bbc_pool_protocol::rpc::RpcClient;
use bbc_pool_protocol::{ALGO, EPOCH_LENGTH, MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, decode_mainnet};
use bbc_types::U256;
use bbc_types::coinbase_id;
use bbc_types::header::{BlockHeader, HEADER_VERSION};
use serde_json::Value;

/// A checked work template the pool is currently serving.
#[derive(Clone, Debug)]
pub struct PoolWork {
    /// Template id hex.
    pub template: String,
    /// PoW pre-image.
    pub pow_preimage: Hash32,
    /// Height.
    pub height: u64,
    /// Network target.
    pub target: U256,
    /// Header rebuilt from the template (nonce/mix zero).
    pub header: BlockHeader,
    /// Coinbase reward sum.
    pub reward: u128,
}

fn hex32(s: &str) -> Result<[u8; 32], String> {
    let h = s.strip_prefix("0x").unwrap_or(s);
    let b = hex::decode(h).map_err(|_| "bad hex32")?;
    b.try_into().map_err(|_| "hex32 length".into())
}

fn u64_field(v: &Value, name: &str) -> Result<u64, String> {
    match v.get(name) {
        Some(Value::Number(n)) => n.as_u64().ok_or_else(|| format!("{name} u64")),
        Some(Value::String(s)) => s.parse().map_err(|_| format!("{name} u64")),
        _ => Err(format!("missing {name}")),
    }
}

/// Parse and verify a getwork v2 result for mainnet.
pub fn parse_work(v: &Value, payout: &str) -> Result<PoolWork, String> {
    let version = u64_field(v, "version")?;
    if version != 2 {
        return Err(format!("getwork version {version}"));
    }
    let network = v.get("network").and_then(Value::as_str).unwrap_or("");
    if network != "mainnet" {
        return Err(format!("expected mainnet, got {network}"));
    }
    let chain_id = u64_field(v, "chain_id")?;
    if chain_id != u64::from(MAINNET_CHAIN_ID) {
        return Err("chain_id mismatch".into());
    }
    let genesis = v.get("genesis_hash").and_then(Value::as_str).unwrap_or("");
    if genesis != MAINNET_GENESIS_ID {
        return Err("genesis mismatch".into());
    }
    let algo = v.get("algo").and_then(Value::as_str).unwrap_or("");
    if algo != ALGO {
        return Err("algo mismatch".into());
    }
    let height = u64_field(v, "height")?;
    if height == 0 {
        return Err("height 0 is genesis".into());
    }
    let epoch = u64_field(v, "epoch")?;
    if epoch != height / EPOCH_LENGTH {
        return Err("epoch mismatch".into());
    }
    let target_hex = v.get("target").and_then(Value::as_str).ok_or("target")?;
    let target = U256::from_be_bytes(hex32(target_hex)?);
    if target.is_zero() {
        return Err("zero target".into());
    }
    let h = v.get("header").ok_or("header")?;
    let header = BlockHeader {
        version: u32::try_from(u64_field(h, "version")?).map_err(|_| "header.version")?,
        chain_id: u32::try_from(u64_field(h, "chain_id")?).map_err(|_| "header.chain_id")?,
        height: u64_field(h, "height")?,
        prev_id: Hash32(hex32(
            h.get("prev_id").and_then(Value::as_str).ok_or("prev_id")?,
        )?),
        timestamp: u64_field(h, "timestamp")?,
        tx_root: Hash32(hex32(
            h.get("tx_root").and_then(Value::as_str).ok_or("tx_root")?,
        )?),
        state_root: Hash32(hex32(
            h.get("state_root")
                .and_then(Value::as_str)
                .ok_or("state_root")?,
        )?),
        receipts_root: Hash32(hex32(
            h.get("receipts_root")
                .and_then(Value::as_str)
                .ok_or("receipts_root")?,
        )?),
        target: U256::from_be_bytes(hex32(
            h.get("target")
                .and_then(Value::as_str)
                .ok_or("header.target")?,
        )?),
        base_fee: h
            .get("base_fee")
            .and_then(Value::as_str)
            .ok_or("base_fee")?
            .parse()
            .map_err(|_| "base_fee")?,
        gas_used: u64_field(h, "gas_used")?,
        gas_limit: u64_field(h, "gas_limit")?,
        nonce: 0,
        mix_hash: Hash32::ZERO,
    };
    if header.version != HEADER_VERSION {
        return Err("header version".into());
    }
    if header.chain_id != MAINNET_CHAIN_ID {
        return Err("header.chain_id mismatch".into());
    }
    if header.height != height {
        return Err("header.height mismatch".into());
    }
    if header.target != target {
        return Err("header.target mismatch".into());
    }
    let pre = header.pow_preimage_hash();
    let claimed = Hash32(hex32(
        v.get("pow_preimage")
            .and_then(Value::as_str)
            .ok_or("pow_preimage")?,
    )?);
    if claimed != pre {
        return Err("pow_preimage mismatch".into());
    }
    let payout_addr = decode_mainnet(payout).map_err(|e| e.to_string())?;
    let mut reward = 0u128;
    let mut outputs = Vec::new();
    if let Some(outs) = v
        .get("coinbase")
        .and_then(|c| c.get("outputs"))
        .and_then(Value::as_array)
    {
        for o in outs {
            let addr = o.get("address").and_then(Value::as_str).unwrap_or("");
            let decoded = decode_mainnet(addr).map_err(|e| e.to_string())?;
            if decoded != payout_addr {
                return Err("coinbase pays a different address".into());
            }
            let amt: u128 = o
                .get("amount")
                .and_then(Value::as_str)
                .ok_or("coinbase amount")?
                .parse()
                .map_err(|_| "coinbase amount")?;
            reward = reward.saturating_add(amt);
            outputs.push((decoded, amt));
        }
    }
    let tx_count = u64_field(v, "tx_count")?;
    if tx_count == 0 {
        return Err("tx_count 0".into());
    }
    let branch_json = v
        .get("coinbase_branch")
        .and_then(Value::as_array)
        .ok_or("coinbase_branch")?;
    let mut branch = Vec::with_capacity(branch_json.len());
    for item in branch_json {
        let s = item.as_str().ok_or("coinbase_branch hex")?;
        branch.push(Hash32(hex32(s)?));
    }
    let leaf = coinbase_id(header.chain_id, header.height, &outputs);
    let root = merkle_root_from_first(&leaf, &branch, tx_count).ok_or("coinbase branch")?;
    if root != header.tx_root {
        return Err("coinbase branch does not match tx_root".into());
    }
    Ok(PoolWork {
        template: v
            .get("template")
            .and_then(Value::as_str)
            .ok_or("template")?
            .to_string(),
        pow_preimage: pre,
        height,
        target,
        header,
        reward,
    })
}

/// Consistent mainnet template for pool tests that need a live job without a node.
#[cfg(test)]
pub fn test_work(payout: &str) -> PoolWork {
    use bbc_crypto::hash::merkle_root_from_first;
    use bbc_pool_protocol::{ALGO, MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, decode_mainnet};
    use bbc_types::U256;
    use bbc_types::coinbase_id;
    use bbc_types::header::{BlockHeader, HEADER_VERSION};
    use serde_json::json;

    let target = U256::MAX.wrapping_shr(8);
    let mut header = BlockHeader {
        version: HEADER_VERSION,
        chain_id: MAINNET_CHAIN_ID,
        height: 10,
        prev_id: Hash32([1; 32]),
        timestamp: 1_800_000_000,
        tx_root: Hash32::ZERO,
        state_root: Hash32([2; 32]),
        receipts_root: Hash32([3; 32]),
        target,
        base_fee: 1,
        gas_used: 0,
        gas_limit: 30_000_000,
        nonce: 0,
        mix_hash: Hash32::ZERO,
    };
    let addr = decode_mainnet(payout).expect("payout");
    let outputs = [(addr, 1_000u128)];
    let leaf = coinbase_id(header.chain_id, header.height, &outputs);
    header.tx_root = merkle_root_from_first(&leaf, &[], 1).expect("tx root");
    let target_hex = hex::encode(target.to_be_bytes::<32>());
    let v = json!({
        "version": 2,
        "network": "mainnet",
        "chain_id": MAINNET_CHAIN_ID,
        "genesis_hash": MAINNET_GENESIS_ID,
        "algo": ALGO,
        "epoch": 0,
        "template": "11".repeat(32),
        "pow_preimage": header.pow_preimage_hash().to_hex(),
        "height": 10,
        "target": target_hex,
        "header": {
            "version": HEADER_VERSION,
            "chain_id": MAINNET_CHAIN_ID,
            "height": 10,
            "prev_id": header.prev_id.to_hex(),
            "timestamp": header.timestamp,
            "tx_root": header.tx_root.to_hex(),
            "state_root": header.state_root.to_hex(),
            "receipts_root": header.receipts_root.to_hex(),
            "target": target_hex,
            "base_fee": "1",
            "gas_used": 0,
            "gas_limit": 30_000_000
        },
        "coinbase": { "outputs": [{ "address": payout, "amount": "1000" }] },
        "coinbase_branch": [],
        "tx_count": 1
    });
    parse_work(&v, payout).expect("test work")
}

/// Fetch work for the pool payout address.
pub fn fetch_work(rpc: &RpcClient, payout: &str) -> Result<PoolWork, String> {
    let v = rpc.get_work(payout).map_err(|e| e.to_string())?;
    parse_work(&v, payout)
}

/// Normalize a block id hex string for comparison.
pub fn normalize_id(s: &str) -> &str {
    s.strip_prefix("0x").unwrap_or(s)
}

/// Refresh work only when there is no template or the tip moved.
///
/// A mining template's `height` is `tip + 1`, and `header.prev_id` is the tip hash.
/// Fetching on every share would mint new timestamps and fill the node's 64-template cache.
/// Same-height reorgs change `tip_id` even when `tip_height` is unchanged.
pub fn tip_changed(current: Option<&PoolWork>, tip_height: u64, tip_id: Option<&str>) -> bool {
    match current {
        None => true,
        Some(w) => {
            if w.height != tip_height.saturating_add(1) {
                return true;
            }
            if let Some(id) = tip_id {
                return w.header.prev_id.to_hex() != normalize_id(id);
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_crypto::Address;
    use bbc_pool_protocol::encode_mainnet;
    use bbc_types::U256;
    use serde_json::json;

    fn sample(payout: &str) -> (BlockHeader, Value) {
        let target = U256::MAX.wrapping_shr(16);
        let header = BlockHeader {
            version: HEADER_VERSION,
            chain_id: MAINNET_CHAIN_ID,
            height: 10,
            prev_id: Hash32([1; 32]),
            timestamp: 1_800_000_000,
            tx_root: Hash32::ZERO,
            state_root: Hash32([2; 32]),
            receipts_root: Hash32([3; 32]),
            target,
            base_fee: 1,
            gas_used: 0,
            gas_limit: 30_000_000,
            nonce: 0,
            mix_hash: Hash32::ZERO,
        };
        let addr = decode_mainnet(payout).unwrap();
        let outputs = [(addr, 1_000u128)];
        let leaf = coinbase_id(header.chain_id, header.height, &outputs);
        let root = merkle_root_from_first(&leaf, &[], 1).unwrap();
        let mut header = header;
        header.tx_root = root;
        let target_hex = hex::encode(target.to_be_bytes::<32>());
        let v = json!({
            "version": 2,
            "network": "mainnet",
            "chain_id": MAINNET_CHAIN_ID,
            "genesis_hash": MAINNET_GENESIS_ID,
            "algo": ALGO,
            "epoch": 0,
            "template": "11".repeat(32),
            "pow_preimage": header.pow_preimage_hash().to_hex(),
            "height": 10,
            "target": target_hex,
            "header": {
                "version": HEADER_VERSION,
                "chain_id": MAINNET_CHAIN_ID,
                "height": 10,
                "prev_id": header.prev_id.to_hex(),
                "timestamp": header.timestamp,
                "tx_root": header.tx_root.to_hex(),
                "state_root": header.state_root.to_hex(),
                "receipts_root": header.receipts_root.to_hex(),
                "target": target_hex,
                "base_fee": "1",
                "gas_used": 0,
                "gas_limit": 30_000_000
            },
            "coinbase": { "outputs": [{ "address": payout, "amount": "1000" }] },
            "coinbase_branch": [],
            "tx_count": 1
        });
        (header, v)
    }

    #[test]
    fn accepts_consistent_mainnet_template() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let (_h, v) = sample(&payout);
        let w = parse_work(&v, &payout).unwrap();
        assert_eq!(w.height, 10);
        assert_eq!(w.reward, 1000);
    }

    #[test]
    fn rejects_foreign_coinbase() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let other = encode_mainnet(&Address([0x43; 32]));
        let (_h, mut v) = sample(&payout);
        v["coinbase"]["outputs"][0]["address"] = json!(other);
        assert!(parse_work(&v, &payout).is_err());
    }

    #[test]
    fn tip_change_does_not_refetch_same_height() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let (_h, v) = sample(&payout);
        let w = parse_work(&v, &payout).unwrap();
        let tip = w.header.prev_id.to_hex();
        assert!(!tip_changed(Some(&w), 9, Some(&tip)));
        assert!(tip_changed(Some(&w), 10, Some(&tip)));
        assert!(tip_changed(None, 9, None));
    }

    #[test]
    fn same_height_reorg_is_detected() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let (_h, v) = sample(&payout);
        let w = parse_work(&v, &payout).unwrap();
        let other = "22".repeat(32);
        assert!(tip_changed(Some(&w), 9, Some(&other)));
    }

    #[test]
    fn rejects_wrong_header_chain_id() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let (_h, mut v) = sample(&payout);
        v["header"]["chain_id"] = json!(1);
        assert!(parse_work(&v, &payout).is_err());
    }

    #[test]
    fn rejects_truncated_header_chain_id() {
        let payout = encode_mainnet(&Address([0x42; 32]));
        let (_h, mut v) = sample(&payout);
        v["header"]["chain_id"] = json!(u64::from(u32::MAX) + 1);
        assert!(parse_work(&v, &payout).is_err());
    }
}
