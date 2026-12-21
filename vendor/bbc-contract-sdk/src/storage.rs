//! Typed storage helpers on top of [`Host`].

use crate::{Error, Host, Result};

/// Read a `u128` (absent = 0).
pub fn get_u128(h: &impl Host, key: &[u8]) -> Result<u128> {
    let mut buf = [0u8; 16];
    match h.storage_read(key, &mut buf)? {
        None => Ok(0),
        Some(16) => Ok(u128::from_le_bytes(buf)),
        Some(_) => Err(Error::Decode),
    }
}

/// Write a `u128`; zero deletes the slot (refunds its deposit).
pub fn set_u128(h: &mut impl Host, key: &[u8], v: u128) {
    if v == 0 {
        h.storage_remove(key);
    } else {
        h.storage_write(key, &v.to_le_bytes());
    }
}

/// Read a fixed-size record (absent = `None`).
pub fn get_array<const N: usize>(h: &impl Host, key: &[u8]) -> Result<Option<[u8; N]>> {
    let mut buf = [0u8; N];
    match h.storage_read(key, &mut buf)? {
        None => Ok(None),
        Some(n) if n == N => Ok(Some(buf)),
        Some(_) => Err(Error::Decode),
    }
}

/// Read a `u64` (absent = 0).
pub fn get_u64(h: &impl Host, key: &[u8]) -> Result<u64> {
    Ok(get_array::<8>(h, key)?.map(u64::from_le_bytes).unwrap_or(0))
}

/// Write a `u64`; zero deletes.
pub fn set_u64(h: &mut impl Host, key: &[u8], v: u64) {
    if v == 0 {
        h.storage_remove(key);
    } else {
        h.storage_write(key, &v.to_le_bytes());
    }
}
