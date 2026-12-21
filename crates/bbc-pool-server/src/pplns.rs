//! PPLNS: split a block reward across the last `window` shares by difficulty.

/// One credit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credit {
    /// Miner address.
    pub address: String,
    /// Amount in base units.
    pub amount: u128,
}

/// Split `reward` proportional to share difficulty. Dust remainder goes to the first miner.
pub fn split(reward: u128, shares: &[(String, u64)]) -> Vec<Credit> {
    if reward == 0 || shares.is_empty() {
        return Vec::new();
    }
    let total: u128 = shares.iter().map(|(_, d)| u128::from(*d)).sum();
    if total == 0 {
        return Vec::new();
    }
    let mut acc: std::collections::BTreeMap<String, u128> = std::collections::BTreeMap::new();
    let mut paid = 0u128;
    for (addr, diff) in shares {
        let part = reward.saturating_mul(u128::from(*diff)) / total;
        *acc.entry(addr.clone()).or_insert(0) += part;
        paid = paid.saturating_add(part);
    }
    if let Some(first) = shares.first() {
        let rem = reward.saturating_sub(paid);
        *acc.entry(first.0.clone()).or_insert(0) += rem;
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
}
