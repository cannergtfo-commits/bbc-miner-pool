//! Encode `distribute` arguments for the pool payout contract.

use bbc_crypto::Address;

/// Maximum recipients in one `distribute` call (`(65536 - 8) / 48`).
pub const MAX_RECIPIENTS: usize = 1_365;

/// One payout leg.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payout {
    /// Recipient.
    pub to: Address,
    /// Amount in base units.
    pub amount: u128,
}

/// Merge duplicate recipients and reject the zero address. Order is by address bytes.
///
/// The 1,365-recipient cap is enforced by [`encode_distribute`], not here, so callers
/// can aggregate a full payable set and then split it across transactions.
pub fn aggregate_payouts(payouts: &[Payout]) -> Result<Vec<Payout>, &'static str> {
    let mut acc = std::collections::BTreeMap::<[u8; 32], u128>::new();
    for p in payouts {
        if p.amount == 0 {
            return Err("zero amount");
        }
        if p.to.0 == [0u8; 32] {
            return Err("zero address");
        }
        let slot = acc.entry(p.to.0).or_insert(0);
        *slot = slot.checked_add(p.amount).ok_or("amount overflow")?;
    }
    if acc.is_empty() {
        return Err("empty payout batch");
    }
    Ok(acc
        .into_iter()
        .map(|(to, amount)| Payout {
            to: Address(to),
            amount,
        })
        .collect())
}

/// Encode `batch_id ‖ (recipient ‖ amount)*` after recipient aggregation.
pub fn encode_distribute(batch_id: u64, payouts: &[Payout]) -> Result<Vec<u8>, &'static str> {
    let payouts = aggregate_payouts(payouts)?;
    if payouts.len() > MAX_RECIPIENTS {
        return Err("too many recipients");
    }
    let mut out = Vec::with_capacity(8 + payouts.len() * 48);
    out.extend_from_slice(&batch_id.to_le_bytes());
    let mut sum = 0u128;
    for p in &payouts {
        sum = sum.checked_add(p.amount).ok_or("amount overflow")?;
        out.extend_from_slice(&p.to.0);
        out.extend_from_slice(&p.amount.to_le_bytes());
    }
    let _ = sum;
    Ok(out)
}

/// Sum of payout amounts.
pub fn total_amount(payouts: &[Payout]) -> Result<u128, &'static str> {
    let mut sum = 0u128;
    for p in payouts {
        sum = sum.checked_add(p.amount).ok_or("amount overflow")?;
    }
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_exact_length() {
        let p = [Payout {
            to: Address([1; 32]),
            amount: 9,
        }];
        let b = encode_distribute(3, &p).unwrap();
        assert_eq!(b.len(), 8 + 48);
        assert_eq!(&b[..8], &3u64.to_le_bytes());
        assert_eq!(total_amount(&p).unwrap(), 9);
    }

    #[test]
    fn aggregates_duplicate_recipients() {
        let p = [
            Payout {
                to: Address([1; 32]),
                amount: 4,
            },
            Payout {
                to: Address([1; 32]),
                amount: 5,
            },
        ];
        let merged = aggregate_payouts(&p).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].amount, 9);
        let b = encode_distribute(1, &p).unwrap();
        assert_eq!(b.len(), 8 + 48);
    }

    #[test]
    fn aggregate_allows_more_than_one_tx() {
        let mut p = Vec::new();
        for i in 0..(MAX_RECIPIENTS + 1) {
            let mut to = [0u8; 32];
            to[0] = (i % 256) as u8;
            to[1] = (i / 256) as u8;
            to[2] = 1;
            p.push(Payout {
                to: Address(to),
                amount: 1,
            });
        }
        let merged = aggregate_payouts(&p).unwrap();
        assert_eq!(merged.len(), MAX_RECIPIENTS + 1);
        assert_eq!(
            encode_distribute(1, &merged).unwrap_err(),
            "too many recipients"
        );
        assert!(encode_distribute(1, &merged[..MAX_RECIPIENTS]).is_ok());
    }
}
