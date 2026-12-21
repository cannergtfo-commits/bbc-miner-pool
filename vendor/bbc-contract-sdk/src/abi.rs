//! Host-function ABI between contracts and `bbc-vm`. Consensus-critical: changing anything
//! here is a hard fork and must update `docs/VM-ABI.md` in the same commit.
//!
//! All imports live in module [`MODULE`]. Only `i32`/`i64` appear in signatures (the VM
//! rejects floats). Pointers are `i32` offsets into the contract's single linear memory;
//! every `(ptr, len)` pair is bounds-checked and size-capped by the VM **before** any copy,
//! and gas is charged before the host does any work.

/// Import module name.
pub const MODULE: &str = "bbc";

/// Wasm value types used by the ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    /// 32-bit integer.
    I32,
    /// 64-bit integer.
    I64,
}

/// One host import: name, params, results.
#[derive(Clone, Copy, Debug)]
pub struct Import {
    /// Field name inside [`MODULE`].
    pub name: &'static str,
    /// Parameter types.
    pub params: &'static [Ty],
    /// Result types.
    pub results: &'static [Ty],
}

use Ty::{I32, I64};

/// The complete import allowlist. A module importing anything else is rejected.
pub const IMPORTS: &[Import] = &[
    Import {
        name: "input_len",
        params: &[],
        results: &[I32],
    },
    Import {
        name: "input_read",
        params: &[I32],
        results: &[],
    },
    Import {
        name: "set_return",
        params: &[I32, I32],
        results: &[],
    },
    Import {
        name: "revert",
        params: &[I32, I32],
        results: &[],
    },
    Import {
        name: "caller",
        params: &[I32],
        results: &[],
    },
    Import {
        name: "self_address",
        params: &[I32],
        results: &[],
    },
    Import {
        name: "value",
        params: &[I32],
        results: &[],
    },
    Import {
        name: "block_height",
        params: &[],
        results: &[I64],
    },
    Import {
        name: "block_timestamp",
        params: &[],
        results: &[I64],
    },
    Import {
        name: "gas_left",
        params: &[],
        results: &[I64],
    },
    Import {
        name: "storage_read",
        params: &[I32, I32, I32, I32],
        results: &[I32],
    },
    Import {
        name: "storage_write",
        params: &[I32, I32, I32, I32],
        results: &[],
    },
    Import {
        name: "storage_remove",
        params: &[I32, I32],
        results: &[],
    },
    Import {
        name: "emit",
        params: &[I32, I32, I32],
        results: &[],
    },
    Import {
        name: "transfer",
        params: &[I32, I32],
        results: &[I32],
    },
    Import {
        name: "call",
        params: &[I32, I32, I32, I32, I32, I32, I64],
        results: &[I32],
    },
    Import {
        name: "return_data_len",
        params: &[],
        results: &[I32],
    },
    Import {
        name: "return_data_read",
        params: &[I32],
        results: &[],
    },
    Import {
        name: "native",
        params: &[I32, I32, I32, I32],
        results: &[I32],
    },
    Import {
        name: "hash",
        params: &[I32, I32, I32],
        results: &[],
    },
    Import {
        name: "verify_sig",
        params: &[I32, I32, I32, I32, I32, I32, I32, I32, I32],
        results: &[I32],
    },
];

/// Look up an import by name.
pub fn import(name: &str) -> Option<&'static Import> {
    IMPORTS.iter().find(|i| i.name == name)
}

/// Status codes returned by `transfer`, `call` and `native` (and `storage_read` uses
/// [`ABSENT`]). Nonzero means "failed, and that frame's writes were rolled back".
pub mod status {
    /// Success.
    pub const OK: u32 = 0;
    /// Callee reverted (its revert data is the return data).
    pub const REVERTED: u32 = 1;
    /// Callee ran out of its gas allowance.
    pub const OUT_OF_GAS: u32 = 2;
    /// Callee trapped (bounds, unreachable, division by zero, stack overflow...).
    pub const TRAP: u32 = 3;
    /// Call would re-enter a contract that did not opt in to reentrancy.
    pub const REENTRANCY_DENIED: u32 = 4;
    /// Call-depth limit reached.
    pub const CALL_DEPTH: u32 = 5;
    /// No contract at that address.
    pub const NO_CONTRACT: u32 = 6;
    /// Sender balance too small.
    pub const INSUFFICIENT_FUNDS: u32 = 7;
    /// Bad arguments (unknown module, oversized input, invalid callee module...).
    pub const INVALID: u32 = 8;
    /// Native module rejected the call.
    pub const NATIVE_FAILED: u32 = 9;
}

/// `storage_read` result when the key is absent.
pub const ABSENT: i32 = -1;

/// Max storage key length.
pub const MAX_KEY_BYTES: usize = 128;
/// Max return / revert data length.
pub const MAX_RETURN_BYTES: usize = 64 * 1024;
/// Max event data length.
pub const MAX_EVENT_DATA_BYTES: usize = 4 * 1024;
/// Max entry-point name length (matches `bbc_types::tx::MAX_ENTRY_BYTES`).
pub const MAX_ENTRY_BYTES: usize = 64;
/// Max call / native argument length (matches `bbc_types::tx::MAX_ARGS_BYTES`).
pub const MAX_ARGS_BYTES: usize = 64 * 1024;
/// Max hash input per host call.
pub const MAX_HASH_INPUT_BYTES: usize = 64 * 1024;
/// Max public key bytes for `verify_sig`.
pub const MAX_PK_BYTES: usize = 4096;
/// Max signature bytes for `verify_sig`.
pub const MAX_SIG_BYTES: usize = 16 * 1024;
/// Max message / context bytes for `verify_sig`.
pub const MAX_SIG_MSG_BYTES: usize = 64 * 1024;

/// Native module ids reachable from contracts (mirror of `bbc_runtime::modules`).
pub mod native {
    /// Fungible tokens.
    pub const TOKENS: u32 = 1;
    /// NFTs, multi-tokens and game items.
    pub const NFTS: u32 = 2;
    /// Session/game channels.
    pub const CHANNELS: u32 = 3;
    /// Agents registry.
    pub const AGENTS: u32 = 4;
    /// All ids.
    pub const ALL: &[u32] = &[TOKENS, NFTS, CHANNELS, AGENTS];
}

/// Custom section through which a module opts in to reentrancy. Content must be exactly
/// [`REENTRANCY_ALLOW`]; anything else (or no section) means `Deny`. Because the code is
/// immutable, so is the policy.
pub const REENTRANCY_SECTION: &str = "bbc.reentrancy";
/// Opt-in value for [`REENTRANCY_SECTION`].
pub const REENTRANCY_ALLOW: &[u8] = b"allow";

/// Domain tag of the `hash` host function.
pub const HASH_TAG: &str = "BBC/v1/contract-hash";
