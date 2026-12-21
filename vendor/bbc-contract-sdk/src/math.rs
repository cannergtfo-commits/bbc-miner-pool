//! Checked integer math. There are no floats on chain; games use [`Fixed`].

use crate::{Error, Result};

/// `a + b` or `Overflow`.
pub fn add(a: u128, b: u128) -> Result<u128> {
    a.checked_add(b).ok_or(Error::Overflow)
}
/// `a - b` or `Overflow` (underflow).
pub fn sub(a: u128, b: u128) -> Result<u128> {
    a.checked_sub(b).ok_or(Error::Overflow)
}
/// `a * b` or `Overflow`.
pub fn mul(a: u128, b: u128) -> Result<u128> {
    a.checked_mul(b).ok_or(Error::Overflow)
}

/// Full 128x128 -> 256-bit product as (hi, lo).
fn mul_wide(a: u128, b: u128) -> (u128, u128) {
    const MASK: u128 = u64::MAX as u128;
    let (a1, a0) = (a >> 64, a & MASK);
    let (b1, b0) = (b >> 64, b & MASK);
    // Each partial product fits in u128 because each factor is < 2^64.
    let p00 = a0.wrapping_mul(b0);
    let p01 = a0.wrapping_mul(b1);
    let p10 = a1.wrapping_mul(b0);
    let p11 = a1.wrapping_mul(b1);
    let mid = (p00 >> 64)
        .wrapping_add(p01 & MASK)
        .wrapping_add(p10 & MASK);
    let lo = (p00 & MASK) | (mid << 64);
    let hi = p11
        .wrapping_add(p01 >> 64)
        .wrapping_add(p10 >> 64)
        .wrapping_add(mid >> 64);
    (hi, lo)
}

/// `floor(a * b / d)` with a 256-bit intermediate. `Overflow` if `d == 0` or the
/// quotient does not fit in `u128`. Rounds down (in the protocol's favor for payouts).
pub fn mul_div(a: u128, b: u128, d: u128) -> Result<u128> {
    if d == 0 {
        return Err(Error::Overflow);
    }
    let (hi, lo) = mul_wide(a, b);
    if hi >= d {
        return Err(Error::Overflow);
    }
    // Restoring long division of (hi:lo) by d, one bit at a time; remainder stays < d.
    let mut rem = hi;
    let mut q: u128 = 0;
    let mut i = 128u32;
    while i > 0 {
        i = i.wrapping_sub(1);
        let bit = (lo >> i) & 1;
        let carry = rem >> 127;
        rem = (rem << 1) | bit;
        q <<= 1;
        if carry == 1 || rem >= d {
            rem = rem.wrapping_sub(d);
            q |= 1;
        }
    }
    Ok(q)
}

/// Unsigned fixed-point number with 18 decimals (same scale as BBC base units).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fixed(pub u128);

impl Fixed {
    /// Scale (10^18).
    pub const SCALE: u128 = 1_000_000_000_000_000_000;
    /// One.
    pub const ONE: Fixed = Fixed(Self::SCALE);
    /// From an integer.
    pub fn from_int(v: u128) -> Result<Fixed> {
        mul(v, Self::SCALE).map(Fixed)
    }
    /// `num / den` as fixed point.
    pub fn ratio(num: u128, den: u128) -> Result<Fixed> {
        mul_div(num, Self::SCALE, den).map(Fixed)
    }
    /// Checked add.
    pub fn checked_add(self, o: Fixed) -> Result<Fixed> {
        add(self.0, o.0).map(Fixed)
    }
    /// Checked sub.
    pub fn checked_sub(self, o: Fixed) -> Result<Fixed> {
        sub(self.0, o.0).map(Fixed)
    }
    /// Checked multiply (rounds down).
    pub fn checked_mul(self, o: Fixed) -> Result<Fixed> {
        mul_div(self.0, o.0, Self::SCALE).map(Fixed)
    }
    /// Checked divide (rounds down).
    pub fn checked_div(self, o: Fixed) -> Result<Fixed> {
        mul_div(self.0, Self::SCALE, o.0).map(Fixed)
    }
    /// Integer part.
    pub fn floor(self) -> u128 {
        self.0.checked_div(Self::SCALE).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mul_div_matches_reference() {
        assert_eq!(mul_div(10, 20, 3).unwrap(), 66);
        assert_eq!(mul_div(u128::MAX, u128::MAX, u128::MAX).unwrap(), u128::MAX);
        assert_eq!(mul_div(u128::MAX, 2, 4).unwrap(), u128::MAX / 2);
        assert_eq!(mul_div(1, 1, 0), Err(Error::Overflow));
        assert_eq!(mul_div(u128::MAX, 2, 1), Err(Error::Overflow));
        // pseudo-random cross-check against u128 math where it cannot overflow
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..10_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let a = u128::from(x >> 1);
            let b = u128::from(x.rotate_left(17) >> 3);
            let d = u128::from(x.rotate_left(29) | 1);
            assert_eq!(mul_div(a, b, d).unwrap(), a * b / d);
        }
    }

    #[test]
    fn fixed_point() {
        let half = Fixed::ratio(1, 2).unwrap();
        assert_eq!(
            half.checked_mul(Fixed::from_int(10).unwrap())
                .unwrap()
                .floor(),
            5
        );
        assert_eq!(
            Fixed::ONE.checked_div(half).unwrap(),
            Fixed::from_int(2).unwrap()
        );
        assert_eq!(Fixed(0).checked_sub(Fixed(1)), Err(Error::Overflow));
        assert_eq!(add(u128::MAX, 1), Err(Error::Overflow));
    }
}
