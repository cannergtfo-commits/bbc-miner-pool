//! # bbc-contract-env
//!
//! Implements [`bbc_contract_sdk::Host`] on top of the `bbc` host imports, provides the
//! [`export!`] macro that turns `fn(&mut WasmHost) -> Result<()>` into wasm entry points,
//! and a panic handler that traps (a trap reverts the frame).
//!
//! This is the **only** guest crate that uses `unsafe`, confined to the `ffi` module:
//! declaring the imports (`unsafe extern`, each marked `safe fn` because the VM
//! bounds-checks every pointer/length pair and can never write outside the slice we pass)
//! and `#[unsafe(no_mangle)]` on generated exports. Guest code runs inside the VM sandbox;
//! nothing here can affect the node's memory safety.

#![no_std]

use bbc_contract_sdk::abi::{self, status};
use bbc_contract_sdk::{Addr, Error, Host, Result, Topic};

#[allow(unsafe_code)]
mod ffi {
    // Pointers are passed as i32 offsets into this module's own linear memory. The VM
    // validates `ptr + len <= memory size` and the per-call size caps before touching
    // memory, and only writes into the exact `(ptr, len)` region we hand it.
    #[link(wasm_import_module = "bbc")]
    unsafe extern "C" {
        pub safe fn input_len() -> i32;
        pub safe fn input_read(ptr: i32);
        pub safe fn set_return(ptr: i32, len: i32);
        pub safe fn revert(ptr: i32, len: i32);
        pub safe fn caller(ptr: i32);
        pub safe fn self_address(ptr: i32);
        pub safe fn value(ptr: i32);
        pub safe fn block_height() -> i64;
        pub safe fn block_timestamp() -> i64;
        pub safe fn storage_read(kp: i32, kl: i32, op: i32, oc: i32) -> i32;
        pub safe fn storage_write(kp: i32, kl: i32, vp: i32, vl: i32);
        pub safe fn storage_remove(kp: i32, kl: i32);
        pub safe fn emit(tp: i32, dp: i32, dl: i32);
        pub safe fn transfer(to: i32, amount: i32) -> i32;
        pub safe fn call(to: i32, value: i32, ep: i32, el: i32, ap: i32, al: i32, gas: i64) -> i32;
        pub safe fn return_data_len() -> i32;
        pub safe fn return_data_read(ptr: i32);
        pub safe fn native(module: i32, method: i32, ap: i32, al: i32) -> i32;
        pub safe fn hash(p: i32, n: i32, out: i32);
    }
}

/// Wasm pointer of a slice (wasm32: addresses fit in i32 by construction).
fn p(b: &[u8]) -> i32 {
    i32::try_from(b.as_ptr() as usize).unwrap_or(-1)
}
fn pm(b: &mut [u8]) -> i32 {
    i32::try_from(b.as_mut_ptr() as usize).unwrap_or(-1)
}
/// Length as i32; an impossible length becomes -1, which the VM rejects (trap).
fn l(b: &[u8]) -> i32 {
    i32::try_from(b.len()).unwrap_or(-1)
}
fn st(code: i32) -> Result<()> {
    match u32::try_from(code) {
        Ok(status::OK) => Ok(()),
        Ok(s) => Err(Error::Host(s)),
        Err(_) => Err(Error::Host(status::INVALID)),
    }
}

/// The on-chain host. Zero-sized; every method is a metered host call.
#[derive(Debug, Default)]
pub struct WasmHost;

impl Host for WasmHost {
    fn input_len(&self) -> usize {
        usize::try_from(ffi::input_len()).unwrap_or(0)
    }
    fn input(&self, buf: &mut [u8]) -> Result<usize> {
        let n = self.input_len();
        let dst = buf.get_mut(..n).ok_or(Error::BufferTooSmall)?;
        ffi::input_read(pm(dst));
        Ok(n)
    }
    fn set_return(&mut self, data: &[u8]) {
        ffi::set_return(p(data), l(data));
    }
    fn caller(&self) -> Addr {
        let mut a = [0u8; 32];
        ffi::caller(pm(&mut a));
        a
    }
    fn self_address(&self) -> Addr {
        let mut a = [0u8; 32];
        ffi::self_address(pm(&mut a));
        a
    }
    fn value(&self) -> u128 {
        let mut v = [0u8; 16];
        ffi::value(pm(&mut v));
        u128::from_le_bytes(v)
    }
    fn block_height(&self) -> u64 {
        u64::try_from(ffi::block_height()).unwrap_or(0)
    }
    fn block_timestamp(&self) -> u64 {
        u64::try_from(ffi::block_timestamp()).unwrap_or(0)
    }
    fn storage_read(&self, key: &[u8], out: &mut [u8]) -> Result<Option<usize>> {
        let n = ffi::storage_read(p(key), l(key), pm(out), l(out));
        if n == abi::ABSENT {
            return Ok(None);
        }
        let n = usize::try_from(n).map_err(|_| Error::Decode)?;
        if n > out.len() {
            return Err(Error::BufferTooSmall);
        }
        Ok(Some(n))
    }
    fn storage_write(&mut self, key: &[u8], value: &[u8]) {
        ffi::storage_write(p(key), l(key), p(value), l(value));
    }
    fn storage_remove(&mut self, key: &[u8]) {
        ffi::storage_remove(p(key), l(key));
    }
    fn emit(&mut self, topic: &Topic, data: &[u8]) {
        ffi::emit(p(topic), p(data), l(data));
    }
    fn transfer(&mut self, to: &Addr, amount: u128) -> Result<()> {
        let a = amount.to_le_bytes();
        st(ffi::transfer(p(to), p(&a)))
    }
    fn call(&mut self, to: &Addr, value: u128, entry: &[u8], args: &[u8], gas: u64) -> Result<()> {
        let v = value.to_le_bytes();
        let g = i64::try_from(gas).unwrap_or(0);
        st(ffi::call(
            p(to),
            p(&v),
            p(entry),
            l(entry),
            p(args),
            l(args),
            g,
        ))
    }
    fn native(&mut self, module: u32, method: u32, args: &[u8]) -> Result<()> {
        let m = i32::try_from(module).unwrap_or(-1);
        let f = i32::try_from(method).unwrap_or(-1);
        st(ffi::native(m, f, p(args), l(args)))
    }
    fn return_data(&self, buf: &mut [u8]) -> Result<usize> {
        let n = usize::try_from(ffi::return_data_len()).unwrap_or(0);
        let dst = buf.get_mut(..n).ok_or(Error::BufferTooSmall)?;
        ffi::return_data_read(pm(dst));
        Ok(n)
    }
    fn hash(&self, data: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        ffi::hash(p(data), l(data), pm(&mut out));
        out
    }
}

/// Run an entry point: `Err` becomes a revert carrying the 4-byte error code.
pub fn run(f: fn(&mut WasmHost) -> Result<()>) {
    let mut h = WasmHost;
    if let Err(e) = f(&mut h) {
        let d = e.revert_data();
        ffi::revert(p(&d), l(&d));
    }
}

/// Export entry points. Each name must be a function in the calling module with the shape
/// `fn(&mut impl Host) -> Result<()>`; it is exported to wasm under the same name.
/// `export!(init, transfer, balance_of);`
#[macro_export]
macro_rules! export {
    ($($name:ident),* $(,)?) => {
        #[doc(hidden)]
        mod __bbc_exports {
            $(
                #[allow(unsafe_code)]
                #[unsafe(no_mangle)]
                #[doc = "Contract entry point."]
                pub extern "C" fn $name() {
                    $crate::run(|h| super::$name(h))
                }
            )*
        }
    };
}

/// Any panic (there should be none: lints deny unwrap/index/arith) traps the frame.
#[cfg(target_arch = "wasm32")]
#[panic_handler]
fn on_panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}
