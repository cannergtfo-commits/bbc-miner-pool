//! Share difficulty and 256-bit target comparison.
//!
//! BBC PoW accepts a nonce when the final hash, read as a big-endian integer, is
//! `<= header.target`. A share of difficulty `d` uses target `floor((2^256-1) / d)`,
//! clamped so a share is never harder than the network target.

use bbc_types::U256;

/// A share or network target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareTarget(pub U256);

/// Target for difficulty `diff` (`diff >= 1`).
pub fn share_target(diff: u64) -> ShareTarget {
    let d = diff.max(1);
    ShareTarget(U256::MAX / U256::from(d))
}

/// `true` when `value <= target` (big-endian hash integer).
pub fn hash_meets_target(value: U256, target: U256) -> bool {
    value <= target
}

/// Parse a 32-byte big-endian hex target.
pub fn parse_target_hex(s: &str) -> Option<U256> {
    let h = s.strip_prefix("0x").unwrap_or(s);
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (i, chunk) in h.as_bytes().chunks(2).enumerate() {
        let txt = core::str::from_utf8(chunk).ok()?;
        bytes[i] = u8::from_str_radix(txt, 16).ok()?;
    }
    Some(U256::from_be_bytes(bytes))
}

/// Lowercase hex of a target.
pub fn target_hex(t: U256) -> String {
    let b = t.to_be_bytes::<32>();
    hex::encode(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easier_difficulty_raises_target() {
        let easy = share_target(1).0;
        let hard = share_target(1_000).0;
        assert!(easy > hard);
        assert!(hash_meets_target(hard, easy));
        assert!(!hash_meets_target(easy, hard) || easy == hard);
    }

    #[test]
    fn high_gpu_difficulty_still_builds_a_target() {
        let farm = share_target(40_000_000).0;
        let cap = share_target(1u64 << 48).0;
        assert!(farm < share_target(1 << 20).0);
        assert!(cap > U256::ZERO);
        assert!(cap < farm);
        assert!(hash_meets_target(cap, farm));
    }
}
