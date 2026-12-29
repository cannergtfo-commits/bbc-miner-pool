//! Pool fee taken from a block reward before the PPLNS split.
//!
//! Fee = floor(reward × bps / 10_000) in base units. Floor never charges more than the
//! configured rate. Miner credits plus the fee always equal the original reward.

use bbc_types::U256;

/// Basis-point denominator: 10_000 bps = 100%.
pub const BPS_DENOM: u128 = 10_000;
/// Highest accepted fee (100%).
pub const MAX_FEE_BPS: u16 = 10_000;

/// Fee in base units for `reward` at `bps`. Uses 256-bit intermediates.
#[must_use]
pub fn fee_amount(reward: u128, bps: u16) -> u128 {
    if reward == 0 || bps == 0 {
        return 0;
    }
    let bps = u128::from(bps.min(MAX_FEE_BPS));
    let fee = (U256::from(reward) * U256::from(bps)) / U256::from(BPS_DENOM);
    u128::try_from(fee).unwrap_or(reward)
}

/// `(fee, miner_reward)` with `fee + miner_reward == reward`.
#[must_use]
pub fn split_reward(reward: u128, bps: u16) -> (u128, u128) {
    let fee = fee_amount(reward, bps);
    (fee, reward.saturating_sub(fee))
}

/// Display percent for stats (`0`, `0.1`, `1.25`). Trailing zeros trimmed.
#[must_use]
pub fn fee_percent_string(bps: u16) -> String {
    let whole = bps / 100;
    let frac = bps % 100;
    if frac == 0 {
        return whole.to_string();
    }
    if frac.is_multiple_of(10) {
        format!("{whole}.{}", frac / 10)
    } else {
        format!("{whole}.{frac:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pplns;

    #[test]
    fn zero_bps_takes_nothing() {
        assert_eq!(fee_amount(0, 0), 0);
        assert_eq!(fee_amount(1_000_000, 0), 0);
        assert_eq!(split_reward(12345, 0), (0, 12345));
        assert_eq!(fee_percent_string(0), "0");
    }

    #[test]
    fn ten_bps_is_one_tenth_percent() {
        // 10 bps = 0.1%. 1_000_000 * 10 / 10_000 = 1_000.
        assert_eq!(fee_amount(1_000_000, 10), 1_000);
        assert_eq!(split_reward(1_000_000, 10), (1_000, 999_000));
        assert_eq!(fee_percent_string(10), "0.1");
        assert_eq!(fee_percent_string(100), "1");
        assert_eq!(fee_percent_string(125), "1.25");
    }

    #[test]
    fn rounding_floors_and_never_exceeds_the_rate() {
        // 1 * 10 / 10_000 = 0.001 → floor 0, remainder stays with miners.
        assert_eq!(fee_amount(1, 10), 0);
        assert_eq!(split_reward(1, 10), (0, 1));
        // 999 * 10 / 10_000 = 0.999 → 0.
        assert_eq!(fee_amount(999, 10), 0);
        // 1000 * 10 / 10_000 = 1 exactly.
        assert_eq!(fee_amount(1_000, 10), 1);
        // 1001 * 10 / 10_000 = 1.001 → 1, not 2.
        assert_eq!(fee_amount(1_001, 10), 1);
        let reward = 1_001u128;
        let fee = fee_amount(reward, 10);
        // fee / reward <= 10 / 10_000  ⇔  fee * 10_000 <= reward * 10
        assert!(fee.saturating_mul(BPS_DENOM) <= reward.saturating_mul(10));
    }

    #[test]
    fn miners_plus_fee_equal_the_reward() {
        let shares = vec![("a".into(), 3u64), ("b".into(), 1), ("a".into(), 2)];
        for (reward, bps) in [
            (0u128, 0u16),
            (1, 0),
            (1, 10),
            (999, 10),
            (1_000, 10),
            (1_001, 10),
            (1_000_000, 10),
            (u128::MAX / 4, 10),
            (50_000, 0),
            (50_000, 10),
        ] {
            let (fee, miner_reward) = split_reward(reward, bps);
            let credits = pplns::split(miner_reward, &shares);
            let miner_sum: u128 = credits.iter().map(|c| c.amount).sum();
            if miner_reward == 0 || shares.is_empty() {
                assert_eq!(miner_sum, 0);
            } else {
                assert_eq!(miner_sum, miner_reward);
            }
            assert_eq!(fee.saturating_add(miner_sum), reward);
        }
    }
}
