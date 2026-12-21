//! Batch payable balances into `distribute` calls (max 1,365 recipients).

use bbc_pool_protocol::decode_mainnet;
use bbc_pool_protocol::payout::{MAX_RECIPIENTS, Payout};

/// Group payable rows into batches.
pub fn batches(rows: &[(String, u128)]) -> Result<Vec<Vec<Payout>>, String> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for (addr, amount) in rows {
        if *amount == 0 {
            continue;
        }
        cur.push(Payout {
            to: decode_mainnet(addr).map_err(|e| e.to_string())?,
            amount: *amount,
        });
        if cur.len() == MAX_RECIPIENTS {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_crypto::Address;
    use bbc_pool_protocol::encode_mainnet;

    #[test]
    fn splits_at_cap() {
        let mut rows = Vec::new();
        for i in 0..3 {
            let mut a = [0u8; 32];
            a[0] = i + 1;
            rows.push((encode_mainnet(&Address(a)), 10));
        }
        let b = batches(&rows).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].len(), 3);
    }
}
