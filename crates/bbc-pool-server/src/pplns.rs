//! PPLNS: split a block reward across the last `window` shares by difficulty.

use bbc_types::U256;

/// One credit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credit {
    /// Miner address.
    pub address: String,
    /// Amount in base units.
    pub amount: u128,
}

/// Split `reward` proportional to aggregated miner difficulty.
///
/// Difficulty is summed per miner first, then each share is
/// `(reward * miner_diff) / total` using 256-bit intermediates. Dust remainder goes to
/// the lexicographically first miner so the split is deterministic.
pub fn split(reward: u128, shares: &[(String, u64)]) -> Vec<Credit> {
    if reward == 0 || shares.is_empty() {
        return Vec::new();
    }
    let mut diffs: std::collections::BTreeMap<String, u128> = std::collections::BTreeMap::new();
    for (addr, diff) in shares {
        let slot = diffs.entry(addr.clone()).or_insert(0);
        *slot = slot.saturating_add(u128::from(*diff));
    }
    let total: u128 = diffs.values().copied().sum();
    if total == 0 {
        return Vec::new();
    }
    let reward_u = U256::from(reward);
    let total_u = U256::from(total);
    let mut acc: std::collections::BTreeMap<String, u128> = std::collections::BTreeMap::new();
    let mut paid = 0u128;
    for (addr, diff) in &diffs {
        let part_u = (reward_u * U256::from(*diff)) / total_u;
        let part = u128::try_from(part_u).unwrap_or(0);
        if part > 0 {
            acc.insert(addr.clone(), part);
        }
        paid = paid.saturating_add(part);
    }
    if let Some(first) = diffs.keys().next() {
        let rem = reward.saturating_sub(paid);
        if rem > 0 {
            *acc.entry(first.clone()).or_insert(0) += rem;
        }
    }
    acc.into_iter()
        .filter(|(_, a)| *a > 0)
        .map(|(address, amount)| Credit { address, amount })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_conserves() {
        let shares = vec![("a".into(), 1), ("b".into(), 1), ("a".into(), 2)];
        let c = split(100, &shares);
        let sum: u128 = c.iter().map(|x| x.amount).sum();
        assert_eq!(sum, 100);
        let a = c.iter().find(|x| x.address == "a").unwrap().amount;
        let b = c.iter().find(|x| x.address == "b").unwrap().amount;
        assert_eq!(a + b, 100);
        assert!(a > b);
    }

    #[test]
    fn aggregates_before_dividing() {
        // Per-share floor would assign a: floor(10*1/3)+floor(10*1/3)=6 and b: 3, dust 1.
        // Aggregated: a has diff 2 → floor(20/3)=6, b has 1 → 3, remainder 1 to "a".
        let shares = vec![("b".into(), 1), ("a".into(), 1), ("a".into(), 1)];
        let c = split(10, &shares);
        let sum: u128 = c.iter().map(|x| x.amount).sum();
        assert_eq!(sum, 10);
        let a = c.iter().find(|x| x.address == "a").unwrap().amount;
        let b = c.iter().find(|x| x.address == "b").unwrap().amount;
        assert_eq!(a, 7);
        assert_eq!(b, 3);
    }

    #[test]
    fn large_reward_does_not_saturate() {
        let reward = u128::MAX / 2;
        let shares = vec![("a".into(), 3), ("b".into(), 1)];
        let c = split(reward, &shares);
        let sum: u128 = c.iter().map(|x| x.amount).sum();
        assert_eq!(sum, reward);
    }
}
