//! Shared protocol for the BBC mining pool: mainnet constants, Stratum messages,
//! 64-bit nonce partitioning, share-target math, and `distribute` argument encoding.

#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::unwrap_used,
        clippy::expect_used
    )
)]

pub mod address;
pub mod difficulty;
pub mod http;
pub mod nonce;
pub mod payout;
pub mod rpc;
pub mod stratum;

pub use address::{
    MAINNET_CHAIN_ID, MAINNET_GENESIS_ID, canonical_mainnet, decode_mainnet, encode_mainnet,
    is_zero_address,
};
pub use difficulty::{ShareTarget, hash_meets_target, share_target};
pub use nonce::{NONCE_PREFIX_BITS, NONCE_SEARCH_BITS, NonceRange, partition};
pub use payout::{MAX_RECIPIENTS, Payout, aggregate_payouts, encode_distribute};
pub use stratum::{JobNotify, StratumRequest, StratumResponse};

/// Coinbase maturity and recommended confirmations on BBC mainnet.
pub const MATURITY_BLOCKS: u64 = 120;
/// ProgPoW epoch length.
pub const EPOCH_LENGTH: u64 = 15_000;
/// Algorithm label served by `bbc_getWork`.
pub const ALGO: &str = "progpow-0.9.4-bbc";
/// Node work-template cache size. The pool must not thrash this cache.
pub const NODE_TEMPLATE_CACHE: usize = 64;
/// Default loopback JSON-RPC URL.
pub const DEFAULT_RPC: &str = "http://127.0.0.1:8645/rpc";
/// Default SSE new-head URL.
pub const DEFAULT_EVENTS: &str = "http://127.0.0.1:8645/v1/events";
