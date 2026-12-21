//! Per-worker variable difficulty.

/// Adjust difficulty toward `target_shares_per_min`.
pub fn adjust(current: u64, shares_last_min: u64, target_shares_per_min: u64) -> u64 {
    let cur = current.max(1);
    let target = target_shares_per_min.max(1);
    if shares_last_min > target.saturating_mul(2) {
        cur.saturating_mul(2).min(1 << 20)
    } else if shares_last_min.saturating_mul(2) < target {
        (cur / 2).max(1)
    } else {
        cur
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_and_lowers() {
        assert_eq!(adjust(4, 40, 12), 8);
        assert_eq!(adjust(4, 1, 12), 2);
        assert_eq!(adjust(4, 12, 12), 4);
    }
}
