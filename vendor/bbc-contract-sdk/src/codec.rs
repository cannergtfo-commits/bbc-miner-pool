//! Panic-free little-endian codec for contract arguments, return values and storage.

use crate::{Addr, Error, Result};

/// Cursor over input bytes. Every read is bounds-checked.
#[derive(Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// New reader.
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    /// Next `n` bytes.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Error::Decode)?;
        let s = self.buf.get(self.pos..end).ok_or(Error::Decode)?;
        self.pos = end;
        Ok(s)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
    /// `u8`.
    pub fn u8(&mut self) -> Result<u8> {
        Ok(u8::from_le_bytes(self.array()?))
    }
    /// `u32` LE.
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    /// `u64` LE.
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    /// `u128` LE.
    pub fn u128(&mut self) -> Result<u128> {
        Ok(u128::from_le_bytes(self.array()?))
    }
    /// 32-byte address.
    pub fn addr(&mut self) -> Result<Addr> {
        self.array()
    }
    /// `u32`-length-prefixed bytes, at most `max`.
    pub fn bytes(&mut self, max: usize) -> Result<&'a [u8]> {
        let n = usize::try_from(self.u32()?).map_err(|_| Error::Decode)?;
        if n > max {
            return Err(Error::Decode);
        }
        self.take(n)
    }
    /// Error unless all input was consumed (no trailing bytes: one encoding per value).
    pub fn finish(&self) -> Result<()> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(Error::Decode)
        }
    }
}

/// Writer into a fixed buffer.
#[derive(Debug)]
pub struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    /// New writer.
    pub fn new(buf: &'a mut [u8]) -> Self {
        Writer { buf, pos: 0 }
    }
    /// Append raw bytes.
    pub fn put(&mut self, data: &[u8]) -> Result<()> {
        let end = self
            .pos
            .checked_add(data.len())
            .ok_or(Error::BufferTooSmall)?;
        self.buf
            .get_mut(self.pos..end)
            .ok_or(Error::BufferTooSmall)?
            .copy_from_slice(data);
        self.pos = end;
        Ok(())
    }
    /// `u8`.
    pub fn u8(&mut self, v: u8) -> Result<()> {
        self.put(&[v])
    }
    /// `u32` LE.
    pub fn u32(&mut self, v: u32) -> Result<()> {
        self.put(&v.to_le_bytes())
    }
    /// `u64` LE.
    pub fn u64(&mut self, v: u64) -> Result<()> {
        self.put(&v.to_le_bytes())
    }
    /// `u128` LE.
    pub fn u128(&mut self, v: u128) -> Result<()> {
        self.put(&v.to_le_bytes())
    }
    /// Written prefix.
    pub fn written(&self) -> &[u8] {
        self.buf.get(..self.pos).unwrap_or(&[])
    }
}

/// Concatenate a one-byte prefix and up to three parts into a storage key buffer.
/// Returns the used length. Keys are prefix-namespaced so two maps can never collide.
pub fn key(buf: &mut [u8], prefix: u8, parts: &[&[u8]]) -> Result<usize> {
    let mut w = Writer::new(buf);
    w.u8(prefix)?;
    for p in parts {
        w.put(p)?;
    }
    Ok(w.pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_strictness() {
        let mut buf = [0u8; 64];
        let mut w = Writer::new(&mut buf);
        w.u32(7).unwrap();
        w.u128(u128::MAX).unwrap();
        let n = w.pos;
        let mut r = Reader::new(&buf[..n]);
        assert_eq!(r.u32().unwrap(), 7);
        assert_eq!(r.u128().unwrap(), u128::MAX);
        r.finish().unwrap();
        assert_eq!(Reader::new(&[1, 2]).u32(), Err(Error::Decode));
        let mut r = Reader::new(&[1, 0, 0, 0, 9, 9]);
        r.u32().unwrap();
        assert_eq!(r.finish(), Err(Error::Decode));
        // length prefix larger than the cap
        assert_eq!(
            Reader::new(&[0xFF, 0xFF, 0xFF, 0xFF]).bytes(10),
            Err(Error::Decode)
        );
        let mut small = [0u8; 2];
        assert_eq!(Writer::new(&mut small).u32(1), Err(Error::BufferTooSmall));
    }
}
