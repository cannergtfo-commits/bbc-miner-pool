//! Partition the 64-bit nonce: upper 24 bits identify the worker/job prefix, lower 40
//! bits are the worker search space.

/// Bits reserved for the pool-assigned prefix.
pub const NONCE_PREFIX_BITS: u32 = 24;
/// Bits the worker searches.
pub const NONCE_SEARCH_BITS: u32 = 40;
/// Size of one worker search space (`2^40`).
pub const SEARCH_SPACE: u64 = 1 << NONCE_SEARCH_BITS;
/// Number of distinct prefixes (`2^24`).
pub const PREFIX_COUNT: u32 = 1 << NONCE_PREFIX_BITS;

/// Inclusive-exclusive nonce range assigned to one worker for one job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonceRange {
    /// 24-bit prefix.
    pub prefix: u32,
    /// First nonce (`prefix << 40`).
    pub start: u64,
    /// Number of nonces in the range (`2^40`).
    pub count: u64,
}

/// Assign prefix `n` (wrapped into 24 bits) to a worker.
pub fn partition(prefix: u32) -> NonceRange {
    let prefix = prefix & (PREFIX_COUNT - 1);
    let start = u64::from(prefix) << NONCE_SEARCH_BITS;
    NonceRange {
        prefix,
        start,
        count: SEARCH_SPACE,
    }
}

/// Whether `nonce` belongs to `range`.
///
/// Uses subtraction so the final partition still includes `u64::MAX`.
pub fn contains(range: NonceRange, nonce: u64) -> bool {
    nonce >= range.start && nonce.saturating_sub(range.start) < range.count
}

/// Extract the 24-bit prefix of a nonce.
pub fn prefix_of(nonce: u64) -> u32 {
    (nonce >> NONCE_SEARCH_BITS) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_cover_without_overlap() {
        let a = partition(0);
        let b = partition(1);
        assert_eq!(a.start, 0);
        assert_eq!(a.count, 1 << 40);
        assert_eq!(b.start, 1 << 40);
        assert!(contains(a, 0));
        assert!(contains(a, (1 << 40) - 1));
        assert!(!contains(a, 1 << 40));
        assert!(contains(b, 1 << 40));
        assert_eq!(prefix_of(b.start + 7), 1);
        assert_eq!(partition(PREFIX_COUNT).prefix, 0);
    }

    #[test]
    fn final_partition_includes_u64_max() {
        let last = partition(PREFIX_COUNT - 1);
        assert!(contains(last, u64::MAX));
        assert!(contains(last, last.start));
        assert!(!contains(last, last.start - 1));
    }
}
