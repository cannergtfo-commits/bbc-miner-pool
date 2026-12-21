//! # bbc-contract-sdk
//!
//! The contract-side half of the Blazar Bot Chain VM (track T5). `no_std`, no `unsafe`,
//! no allocator required.
//!
//! * [`abi`] is the single source of truth for the host-function ABI (import names,
//!   signatures, status codes and size caps). `bbc-vm` links against exactly this table,
//!   so the host and the SDK cannot drift.
//! * [`Host`] is the interface contract logic is written against. On chain it is backed by
//!   the `bbc` imports (see `contracts/bbc-contract-env`); in native unit tests it is backed
//!   by [`mock::MockHost`] (feature `mock`).
//! * [`math`] gives checked `u128` arithmetic and a 256-bit `mul_div` (no floats anywhere:
//!   the VM rejects float opcodes at deploy time).
//! * [`codec`] reads and writes fixed-width little-endian values without panicking.
//!
//! Contract entry points have the shape `fn(&mut impl Host) -> Result<(), Error>`. The
//! on-chain glue turns `Err` into a `revert`, which rolls back every write of the frame.

#![no_std]
#![cfg_attr(test, allow(clippy::arithmetic_side_effects))]

#[cfg(any(feature = "mock", test))]
extern crate alloc;

pub mod abi;
pub mod codec;
pub mod commit_reveal;
pub mod math;
#[cfg(any(feature = "mock", test))]
pub mod mock;
pub mod storage;

/// A 32-byte account or contract address.
pub type Addr = [u8; 32];
/// A 32-byte event topic.
pub type Topic = [u8; 32];

/// Errors a contract can return. The numeric code is what goes into the revert data
/// (4 bytes, little-endian), so callers and indexers can decode it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Input or stored bytes are malformed.
    Decode,
    /// Checked arithmetic overflowed or underflowed.
    Overflow,
    /// Caller is not allowed to do this.
    Unauthorized,
    /// Item or record does not exist.
    NotFound,
    /// Item or record already exists.
    AlreadyExists,
    /// Balance or allowance too small.
    Insufficient,
    /// The action is not valid in the current state.
    InvalidState,
    /// A caller-supplied buffer is too small for the data.
    BufferTooSmall,
    /// Bad argument value.
    InvalidArgument,
    /// A host call (transfer, sub-call or native module) failed with this status.
    Host(u32),
}

impl Error {
    /// Stable numeric code.
    pub fn code(self) -> u32 {
        match self {
            Error::Decode => 1,
            Error::Overflow => 2,
            Error::Unauthorized => 3,
            Error::NotFound => 4,
            Error::AlreadyExists => 5,
            Error::Insufficient => 6,
            Error::InvalidState => 7,
            Error::BufferTooSmall => 8,
            Error::InvalidArgument => 9,
            Error::Host(s) => 0x1000_u32.saturating_add(s.min(0xFFF)),
        }
    }
    /// Revert payload: `code` as 4 little-endian bytes.
    pub fn revert_data(self) -> [u8; 4] {
        self.code().to_le_bytes()
    }
}

/// Contract result.
pub type Result<T> = core::result::Result<T, Error>;

/// Everything a contract can ask of the chain. Every call is metered by the VM.
pub trait Host {
    /// Length of the call arguments.
    fn input_len(&self) -> usize;
    /// Copy the call arguments into `buf`; returns the length, or `BufferTooSmall`.
    fn input(&self, buf: &mut [u8]) -> Result<usize>;
    /// Set the return data of this call (last call wins).
    fn set_return(&mut self, data: &[u8]);
    /// Immediate caller (account or contract).
    fn caller(&self) -> Addr;
    /// This contract's address.
    fn self_address(&self) -> Addr;
    /// Native BBC (base units) sent with this call.
    fn value(&self) -> u128;
    /// Current block height.
    fn block_height(&self) -> u64;
    /// Current block timestamp. Miner-influenced: never use it for randomness.
    fn block_timestamp(&self) -> u64;
    /// Read a storage value into `out`; `Ok(None)` if absent, `BufferTooSmall` if `out`
    /// is shorter than the value.
    fn storage_read(&self, key: &[u8], out: &mut [u8]) -> Result<Option<usize>>;
    /// Write a storage value.
    fn storage_write(&mut self, key: &[u8], value: &[u8]);
    /// Delete a storage value (refunds its storage deposit).
    fn storage_remove(&mut self, key: &[u8]);
    /// Emit an event.
    fn emit(&mut self, topic: &Topic, data: &[u8]);
    /// Send native BBC from this contract.
    fn transfer(&mut self, to: &Addr, amount: u128) -> Result<()>;
    /// Call another contract with at most `gas` gas. Its return data is then available
    /// through [`Host::return_data`]. A failed sub-call rolls back only its own writes.
    fn call(&mut self, to: &Addr, value: u128, entry: &[u8], args: &[u8], gas: u64) -> Result<()>;
    /// Call a protocol-native module (1 tokens, 2 NFTs/items, 3 channels, 4 agents).
    /// Output is available through [`Host::return_data`].
    fn native(&mut self, module: u32, method: u32, args: &[u8]) -> Result<()>;
    /// Copy the return data of the last `call`/`native` into `buf`.
    fn return_data(&self, buf: &mut [u8]) -> Result<usize>;
    /// Domain-separated SHA3-256 (tag `BBC/v1/contract-hash`).
    fn hash(&self, data: &[u8]) -> [u8; 32];
}

/// Build a topic from a short ASCII name (zero padded, truncated at 32 bytes).
// The loop guard keeps `i < 32` and `i < b.len()`, so neither index can panic; `const fn`
// cannot use iterators.
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
pub const fn topic(name: &str) -> Topic {
    let b = name.as_bytes();
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < b.len() && i < 32 {
        out[i] = b[i];
        i += 1;
    }
    out
}
