//! Commit-reveal helper for game randomness (SPEC.md section 5.7). Block hashes and
//! timestamps are miner-influenced; commit-reveal plus a reveal timeout is the default.

use crate::{Addr, Error, Host, Result, codec::Writer};

/// Commitment = H(player || round || value || salt). Binding the player and round stops
/// one player from copying another's commitment, and replaying it in a later round.
pub fn commitment(
    h: &impl Host,
    player: &Addr,
    round: u64,
    value: &[u8; 32],
    salt: &[u8; 32],
) -> Result<[u8; 32]> {
    let mut buf = [0u8; 32 + 8 + 32 + 32];
    let mut w = Writer::new(&mut buf);
    w.put(player)?;
    w.u64(round)?;
    w.put(value)?;
    w.put(salt)?;
    Ok(h.hash(w.written()))
}

/// Check a reveal against a stored commitment.
pub fn verify(
    h: &impl Host,
    stored: &[u8; 32],
    player: &Addr,
    round: u64,
    value: &[u8; 32],
    salt: &[u8; 32],
) -> Result<()> {
    if &commitment(h, player, round, value, salt)? == stored {
        Ok(())
    } else {
        Err(Error::InvalidArgument)
    }
}

/// Mix several revealed values into one 32-byte seed (order-dependent on purpose).
pub fn mix(h: &impl Host, a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut buf = [0u8; 64];
    let (x, y) = buf.split_at_mut(32);
    x.copy_from_slice(a);
    y.copy_from_slice(b);
    h.hash(&buf)
}
