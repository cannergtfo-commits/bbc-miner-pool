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

/// Encode `batch_id ‖ (recipient ‖ amount)*`.
pub fn encode_distribute(batch_id: u64, payouts: &[Payout]) -> Result<Vec<u8>, &'static str> {
    if payouts.is_empty() {
        return Err("empty payout batch");
    }
    if payouts.len() > MAX_RECIPIENTS {
        return Err("too many recipients");
    }
    let mut out = Vec::with_capacity(8 + payouts.len() * 48);
    out.extend_from_slice(&batch_id.to_le_bytes());
    let mut sum = 0u128;
    for p in payouts {
        if p.amount == 0 {
            return Err("zero amount");
        }
        if p.to.0 == [0u8; 32] {
            return Err("zero address");
        }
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
}
