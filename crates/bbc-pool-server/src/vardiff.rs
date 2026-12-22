//! Per-worker variable difficulty.

/// Default vardiff ceiling (`1 << 48`). High enough for multi-GPU farms and TH/s rigs.
pub const DEFAULT_MAX_DIFFICULTY: u64 = 1 << 48;
/// Hard upper bound for `max_difficulty`. Doubling a value at this cap still fits in `u64`,
/// and the value also fits in SQLite's signed 64-bit INTEGER.
pub const MAX_DIFFICULTY_LIMIT: u64 = 1 << 62;
/// Default floor for vardiff and resumed worker difficulty.
pub const DEFAULT_MIN_DIFFICULTY: u64 = 1;
/// Default starting difficulty for a worker the pool has not seen.
pub const DEFAULT_START_DIFFICULTY: u64 = 65_536;

/// Clamp `difficulty` into `[min_difficulty, max_difficulty]`, with both ends at least 1.
pub fn clamp_difficulty(difficulty: u64, min_difficulty: u64, max_difficulty: u64) -> u64 {
    let min = min_difficulty.max(1);
    let max = max_difficulty.max(min).min(MAX_DIFFICULTY_LIMIT);
    difficulty.max(1).clamp(min, max)
}

/// Difficulty to assign on `mining.authorize`.
///
/// A returning worker resumes `workers.difficulty`. A new worker starts at `start_difficulty`.
/// Both are clamped to `[min_difficulty, max_difficulty]`.
pub fn resume_difficulty(
    stored: Option<u64>,
    start_difficulty: u64,
    min_difficulty: u64,
    max_difficulty: u64,
) -> u64 {
    match stored {
        Some(d) if d > 0 => clamp_difficulty(d, min_difficulty, max_difficulty),
        _ => clamp_difficulty(start_difficulty, min_difficulty, max_difficulty),
    }
}

/// Adjust difficulty toward `target_shares_per_min`.
///
/// Modest overshoot still doubles, matching the original vardiff step. A share rate far
/// above the target (a GPU joining at a low difficulty) scales faster so the worker
/// reaches a stable difficulty before the submit-rate cap.
pub fn adjust(
    current: u64,
    shares_last_min: u64,
    target_shares_per_min: u64,
    min_difficulty: u64,
    max_difficulty: u64,
) -> u64 {
    let min = min_difficulty.max(1);
    let max = max_difficulty.max(min).min(MAX_DIFFICULTY_LIMIT);
    let cur = clamp_difficulty(current, min, max);
    let target = target_shares_per_min.max(1);
    if shares_last_min > target.saturating_mul(2) {
        let ratio = shares_last_min / target;
        let factor = if ratio >= 16 {
            8
        } else if ratio >= 8 {
            4
        } else {
            2
        };
        cur.saturating_mul(factor).min(max).max(min)
    } else if shares_last_min.saturating_mul(2) < target {
        (cur / 2).max(min)
    } else {
        cur
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbc_pool_protocol::difficulty::share_target;

    #[test]
    fn raises_and_lowers() {
        assert_eq!(adjust(4, 40, 12, 1, DEFAULT_MAX_DIFFICULTY), 8);
        assert_eq!(adjust(4, 1, 12, 1, DEFAULT_MAX_DIFFICULTY), 2);
        assert_eq!(adjust(4, 12, 12, 1, DEFAULT_MAX_DIFFICULTY), 4);
    }

    #[test]
    fn scales_past_old_cap_up_to_farm_difficulties() {
        let max = DEFAULT_MAX_DIFFICULTY;
        let mut diff = 1u64 << 20;
        for _ in 0..32 {
            let next = adjust(diff, 10_000, 12, 1, max);
            assert!(next >= diff, "vardiff dropped while share rate was high");
            assert!(next <= max, "vardiff exceeded max {max}");
            diff = next;
            if diff >= 40_000_000 {
                break;
            }
        }
        assert!(
            diff >= 40_000_000,
            "vardiff stalled at {diff} before a GPU/farm difficulty"
        );
        assert_eq!(adjust(max, 10_000, 12, 1, max), max);
        let near_cap = max / 2;
        assert_eq!(adjust(near_cap, 10_000, 12, 1, max), max);
        let doubled = near_cap.saturating_mul(2);
        assert_eq!(doubled, max);
        assert!(share_target(40_000_000).0 < share_target(1 << 20).0);
        assert!(share_target(max).0 > bbc_types::U256::ZERO);
        assert!(share_target(max).0 < share_target(40_000_000).0);
    }

    #[test]
    fn resume_clamps_stored_difficulty() {
        assert_eq!(
            resume_difficulty(Some(40_000_000), DEFAULT_START_DIFFICULTY, 1, 1 << 48),
            40_000_000
        );
        assert_eq!(
            resume_difficulty(None, DEFAULT_START_DIFFICULTY, 1, 1 << 48),
            DEFAULT_START_DIFFICULTY
        );
        assert_eq!(resume_difficulty(Some(1 << 50), 1, 1, 1 << 48), 1 << 48);
        assert_eq!(resume_difficulty(Some(0), 65_536, 1, 1 << 48), 65_536);
    }
}
