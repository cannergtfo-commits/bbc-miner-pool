//! In-memory [`Host`] for native unit tests of contract logic (feature `mock`).
//!
//! [`MockHost::run`] gives the same all-or-nothing semantics as the VM: if the entry point
//! returns `Err`, every storage write, event and transfer of that run is rolled back.
//! The mock `hash` is NOT the on-chain SHA3; it only needs to be deterministic here.

use crate::abi::status;
use crate::{Addr, Error, Host, Result, Topic};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// A recorded native-module call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeCall {
    /// Module id.
    pub module: u32,
    /// Method id.
    pub method: u32,
    /// Arguments.
    pub args: Vec<u8>,
}

/// Mock host for one contract.
#[derive(Clone, Debug, Default)]
pub struct MockHost {
    /// Contract storage.
    pub storage: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Call input.
    pub input: Vec<u8>,
    /// Return data.
    pub ret: Vec<u8>,
    /// Caller.
    pub caller: Addr,
    /// This contract.
    pub this: Addr,
    /// Value sent with the call.
    pub value: u128,
    /// Block height.
    pub height: u64,
    /// Block timestamp.
    pub timestamp: u64,
    /// Emitted events.
    pub events: Vec<(Topic, Vec<u8>)>,
    /// Contract native balance.
    pub balance: u128,
    /// Outgoing transfers.
    pub transfers: Vec<(Addr, u128)>,
    /// Native module calls.
    pub native_calls: Vec<NativeCall>,
    /// Return data of the last call/native.
    pub last_return: Vec<u8>,
}

impl MockHost {
    /// Run one entry point as `caller` with `input`, atomically.
    pub fn run(
        &mut self,
        caller: Addr,
        input: &[u8],
        f: impl FnOnce(&mut MockHost) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let snapshot = self.clone();
        self.caller = caller;
        self.input = input.to_vec();
        self.ret.clear();
        match f(self) {
            Ok(()) => Ok(core::mem::take(&mut self.ret)),
            Err(e) => {
                *self = snapshot;
                Err(e)
            }
        }
    }
}

impl Host for MockHost {
    fn input_len(&self) -> usize {
        self.input.len()
    }
    fn input(&self, buf: &mut [u8]) -> Result<usize> {
        let n = self.input.len();
        buf.get_mut(..n)
            .ok_or(Error::BufferTooSmall)?
            .copy_from_slice(&self.input);
        Ok(n)
    }
    fn set_return(&mut self, data: &[u8]) {
        self.ret = data.to_vec();
    }
    fn caller(&self) -> Addr {
        self.caller
    }
    fn self_address(&self) -> Addr {
        self.this
    }
    fn value(&self) -> u128 {
        self.value
    }
    fn block_height(&self) -> u64 {
        self.height
    }
    fn block_timestamp(&self) -> u64 {
        self.timestamp
    }
    fn storage_read(&self, key: &[u8], out: &mut [u8]) -> Result<Option<usize>> {
        match self.storage.get(key) {
            None => Ok(None),
            Some(v) => {
                out.get_mut(..v.len())
                    .ok_or(Error::BufferTooSmall)?
                    .copy_from_slice(v);
                Ok(Some(v.len()))
            }
        }
    }
    fn storage_write(&mut self, key: &[u8], value: &[u8]) {
        self.storage.insert(key.to_vec(), value.to_vec());
    }
    fn storage_remove(&mut self, key: &[u8]) {
        self.storage.remove(key);
    }
    fn emit(&mut self, topic: &Topic, data: &[u8]) {
        self.events.push((*topic, data.to_vec()));
    }
    fn transfer(&mut self, to: &Addr, amount: u128) -> Result<()> {
        self.balance = self
            .balance
            .checked_sub(amount)
            .ok_or(Error::Host(status::INSUFFICIENT_FUNDS))?;
        self.transfers.push((*to, amount));
        Ok(())
    }
    fn call(&mut self, _: &Addr, _: u128, _: &[u8], _: &[u8], _: u64) -> Result<()> {
        Err(Error::Host(status::NO_CONTRACT))
    }
    fn native(&mut self, module: u32, method: u32, args: &[u8]) -> Result<()> {
        self.native_calls.push(NativeCall {
            module,
            method,
            args: args.to_vec(),
        });
        self.last_return.clear();
        Ok(())
    }
    fn return_data(&self, buf: &mut [u8]) -> Result<usize> {
        let n = self.last_return.len();
        buf.get_mut(..n)
            .ok_or(Error::BufferTooSmall)?
            .copy_from_slice(&self.last_return);
        Ok(n)
    }
    fn hash(&self, data: &[u8]) -> [u8; 32] {
        // FNV-1a lanes; deterministic, NOT cryptographic, test-only.
        let mut out = [0u8; 32];
        for (lane, chunk) in out.chunks_mut(8).enumerate() {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (lane as u64);
            for b in data {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            chunk.copy_from_slice(&h.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage;

    #[test]
    fn run_is_atomic() {
        let mut h = MockHost::default();
        let r = h.run([1; 32], b"", |h| {
            storage::set_u128(h, b"k", 5);
            Err(Error::InvalidState)
        });
        assert_eq!(r, Err(Error::InvalidState));
        assert!(h.storage.is_empty());
        h.run([1; 32], b"", |h| {
            storage::set_u128(h, b"k", 5);
            Ok(())
        })
        .unwrap();
        assert_eq!(storage::get_u128(&h, b"k").unwrap(), 5);
    }
}
