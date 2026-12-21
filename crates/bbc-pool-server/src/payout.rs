//! Batch payable balances into `distribute` calls (max 1,365 recipients).

use bbc_crypto::Address;
use bbc_pool_protocol::payout::{MAX_RECIPIENTS, Payout, aggregate_payouts};
use bbc_pool_protocol::{canonical_mainnet, is_zero_address};

/// Recipients skipped because they cannot be paid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quarantine {
    /// Stored address string.
    pub address: String,
    /// Why it was skipped.
    pub reason: String,
}

/// Group payable rows into batches, quarantining invalid recipients.
pub fn batches(
    rows: &[(String, u128)],
    payout_contract: Option<&str>,
) -> Result<(Vec<Vec<Payout>>, Vec<Quarantine>), String> {
    let contract = payout_contract
        .map(canonical_mainnet)
        .transpose()
        .map_err(|e| e.to_string())?
        .map(|(a, _)| a);
    let mut accepted = Vec::new();
    let mut quarantined = Vec::new();
    for (addr, amount) in rows {
        if *amount == 0 {
            continue;
        }
        match canonical_mainnet(addr) {
            Ok((decoded, canonical)) => {
                if is_zero_address(&decoded) {
                    quarantined.push(Quarantine {
                        address: canonical,
                        reason: "zero address".into(),
                    });
                    continue;
                }
                if contract == Some(decoded) {
                    quarantined.push(Quarantine {
                        address: canonical,
                        reason: "payout contract".into(),
                    });
                    continue;
                }
                accepted.push(Payout {
                    to: decoded,
                    amount: *amount,
                });
            }
            Err(_) => quarantined.push(Quarantine {
                address: addr.clone(),
                reason: "invalid address".into(),
            }),
        }
    }
    if accepted.is_empty() {
        return Ok((Vec::new(), quarantined));
    }
    let merged = aggregate_payouts(&accepted).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for p in merged {
        cur.push(p);
        if cur.len() == MAX_RECIPIENTS {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok((out, quarantined))
}

/// Whether `addr` is allowed as a miner payout destination.
pub fn miner_address_ok(addr: &Address, payout_contract: Option<&Address>) -> bool {
    if is_zero_address(addr) {
        return false;
    }
    payout_contract != Some(addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_pool_protocol::encode_mainnet;

    #[test]
    fn splits_at_cap() {
        let mut rows = Vec::new();
        for i in 0..3 {
            let mut a = [0u8; 32];
            a[0] = i + 1;
            rows.push((encode_mainnet(&Address(a)), 10));
        }
        let (b, q) = batches(&rows, None).unwrap();
        assert!(q.is_empty());
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].len(), 3);
    }

    #[test]
    fn quarantines_zero_and_contract_without_stalling() {
        let honest = encode_mainnet(&Address([0x42; 32]));
        let zero = encode_mainnet(&Address([0u8; 32]));
        let contract = encode_mainnet(&Address([0x99; 32]));
        let rows = vec![
            (zero, 50),
            (honest.clone(), 40),
            (contract.clone(), 30),
            ("not-an-address".into(), 20),
        ];
        let (b, q) = batches(&rows, Some(&contract)).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].len(), 1);
        assert_eq!(b[0][0].amount, 40);
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn aggregates_duplicate_rows() {
        let a = encode_mainnet(&Address([0x11; 32]));
        let rows = vec![(a.clone(), 4), (a, 5)];
        let (b, q) = batches(&rows, None).unwrap();
        assert!(q.is_empty());
        assert_eq!(b[0].len(), 1);
        assert_eq!(b[0][0].amount, 9);
    }

    #[test]
    fn splits_above_max_recipients() {
        let mut rows = Vec::new();
        for i in 0..(MAX_RECIPIENTS + 1) {
            let mut a = [0u8; 32];
            a[0] = (i % 256) as u8;
            a[1] = (i / 256) as u8;
            a[2] = 1;
            rows.push((encode_mainnet(&Address(a)), 10));
        }
        let (b, q) = batches(&rows, None).unwrap();
        assert!(q.is_empty());
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].len(), MAX_RECIPIENTS);
        assert_eq!(b[1].len(), 1);
        let total: usize = b.iter().map(Vec::len).sum();
        assert_eq!(total, MAX_RECIPIENTS + 1);
    }
}
