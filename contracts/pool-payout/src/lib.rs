//! Stateless batch payout contract for a BBC mining pool.
//!
//! Adminless, immutable, and storage-free: a call never writes a storage slot, so the
//! sender pays no storage deposit. Native BBC attached as call value is forwarded to the
//! packed recipient list; the sum of amounts must equal `h.value()` exactly.
//!
//! `distribute` arguments (little-endian, exact length, no trailing bytes):
//! ```text
//! batch_id u64 ‖ (recipient [32] ‖ amount u128)*
//! ```
//! The list must be non-empty. Every amount must be non-zero. The zero address and
//! `self_address()` are rejected. Addition is checked. After every transfer succeeds the
//! contract emits `PayoutBatch(batch_id ‖ recipient_count u32 ‖ total u128)`.
//!
//! `version` is a read-only view: it rejects attached value and any argument bytes, and
//! returns the ASCII crate version.

#![cfg_attr(target_arch = "wasm32", no_std)]
#![cfg_attr(target_arch = "wasm32", deny(unsafe_code))]

use bbc_contract_sdk::codec::Reader;
use bbc_contract_sdk::{Addr, Error, Host, Result, Topic, topic};

/// Event topic for a completed batch.
pub const PAYOUT_BATCH: Topic = topic("PayoutBatch");

/// ASCII version returned by [`version`].
pub const VERSION: &[u8] = b"pool-payout/1";

/// Maximum call arguments accepted by the VM (`bbc_types::tx::MAX_ARGS_BYTES`).
pub const MAX_INPUT: usize = 64 * 1024;

/// Packed `(recipient, amount)` record length.
pub const RECORD_LEN: usize = 48;

/// `batch_id` prefix length.
pub const BATCH_ID_LEN: usize = 8;

/// Largest recipient count that still fits in [`MAX_INPUT`].
pub const MAX_RECIPIENTS: usize = (MAX_INPUT - BATCH_ID_LEN) / RECORD_LEN;

const ZERO: Addr = [0u8; 32];

/// Scratch buffer for call arguments. Wasm has no allocator; native tests use the same
/// path so the decode logic stays identical. The VM is single-threaded per instance.
struct InputBuf {
    bytes: [u8; MAX_INPUT],
}

impl InputBuf {
    const fn new() -> Self {
        Self {
            bytes: [0u8; MAX_INPUT],
        }
    }
}

#[cfg(target_arch = "wasm32")]
struct WasmInput(core::cell::UnsafeCell<InputBuf>);

#[cfg(target_arch = "wasm32")]
// SAFETY: the BBC VM runs one contract frame at a time on a single thread.
#[allow(unsafe_code)]
unsafe impl Sync for WasmInput {}

#[cfg(target_arch = "wasm32")]
static INPUT: WasmInput = WasmInput(core::cell::UnsafeCell::new(InputBuf::new()));

#[cfg(not(target_arch = "wasm32"))]
std::thread_local! {
    static INPUT: core::cell::RefCell<InputBuf> = const { core::cell::RefCell::new(InputBuf::new()) };
}

fn load_input(h: &impl Host) -> Result<usize> {
    let n = h.input_len();
    if n > MAX_INPUT {
        return Err(Error::Decode);
    }
    #[cfg(target_arch = "wasm32")]
    {
        // SAFETY: the BBC VM instantiates one contract frame at a time on a single
        // thread; this buffer is only borrowed for the duration of the entry point.
        #[allow(unsafe_code)]
        let buf = unsafe { &mut *INPUT.0.get() };
        let dst = buf.bytes.get_mut(..n).ok_or(Error::Decode)?;
        h.input(dst)?;
        Ok(n)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        INPUT.with(|cell| {
            let mut buf = cell.borrow_mut();
            let dst = buf.bytes.get_mut(..n).ok_or(Error::Decode)?;
            h.input(dst)?;
            Ok(n)
        })
    }
}

fn with_input<R>(f: impl FnOnce(&[u8]) -> Result<R>) -> Result<R> {
    #[cfg(target_arch = "wasm32")]
    {
        #[allow(unsafe_code)]
        let buf = unsafe { &*INPUT.0.get() };
        // `load_input` already wrote `n` bytes; callers pass the slice they need.
        f(&buf.bytes)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        INPUT.with(|cell| {
            let buf = cell.borrow();
            f(&buf.bytes)
        })
    }
}

fn is_zero(addr: &Addr) -> bool {
    *addr == ZERO
}

/// Decode and validate a `distribute` payload. Does not move funds.
pub fn parse_batch(input: &[u8], me: Addr) -> Result<(u64, u32, u128)> {
    if input.len() < BATCH_ID_LEN {
        return Err(Error::Decode);
    }
    let rest = input.len().saturating_sub(BATCH_ID_LEN);
    if rest == 0 {
        return Err(Error::InvalidArgument);
    }
    if !rest.is_multiple_of(RECORD_LEN) {
        return Err(Error::Decode);
    }
    let count = rest / RECORD_LEN;
    if count > MAX_RECIPIENTS {
        return Err(Error::InvalidArgument);
    }
    let mut r = Reader::new(input);
    let batch_id = r.u64()?;
    let mut sum = 0u128;
    for _ in 0..count {
        let to = r.addr()?;
        let amount = r.u128()?;
        if amount == 0 {
            return Err(Error::InvalidArgument);
        }
        if is_zero(&to) || to == me {
            return Err(Error::InvalidArgument);
        }
        sum = sum.checked_add(amount).ok_or(Error::Overflow)?;
    }
    r.finish()?;
    let count_u32 = u32::try_from(count).map_err(|_| Error::Overflow)?;
    Ok((batch_id, count_u32, sum))
}

fn emit_batch(h: &mut impl Host, batch_id: u64, count: u32, total: u128) {
    let mut data = [0u8; 8 + 4 + 16];
    data[..8].copy_from_slice(&batch_id.to_le_bytes());
    data[8..12].copy_from_slice(&count.to_le_bytes());
    data[12..].copy_from_slice(&total.to_le_bytes());
    h.emit(&PAYOUT_BATCH, &data);
}

/// `distribute(batch_id, recipients...)`: fan out `h.value()` native BBC.
pub fn distribute(h: &mut impl Host) -> Result<()> {
    let n = load_input(h)?;
    let me = h.self_address();
    let (batch_id, count, sum) = with_input(|buf| {
        let input = buf.get(..n).ok_or(Error::Decode)?;
        parse_batch(input, me)
    })?;
    if sum != h.value() {
        return Err(Error::InvalidArgument);
    }
    // Second pass: every record was already validated, so transfers cannot observe a
    // malformed suffix. A failed transfer reverts the whole frame.
    with_input(|buf| {
        let input = buf.get(..n).ok_or(Error::Decode)?;
        let mut r = Reader::new(input);
        let _ = r.u64()?;
        for _ in 0..count {
            let to = r.addr()?;
            let amount = r.u128()?;
            h.transfer(&to, amount)?;
        }
        r.finish()
    })?;
    emit_batch(h, batch_id, count, sum);
    Ok(())
}

/// Read-only version view. Rejects attached value and any argument bytes.
pub fn version(h: &mut impl Host) -> Result<()> {
    if h.value() != 0 {
        return Err(Error::InvalidArgument);
    }
    if h.input_len() != 0 {
        return Err(Error::Decode);
    }
    h.set_return(VERSION);
    Ok(())
}

#[cfg(target_arch = "wasm32")]
bbc_contract_env::export!(distribute, version);

#[cfg(test)]
mod tests;
