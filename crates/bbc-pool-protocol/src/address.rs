//! Mainnet bech32m address helpers.

use bbc_crypto::{Address, Network};

/// Mainnet chain id (`0xBBC00001`).
pub const MAINNET_CHAIN_ID: u32 = 0xBBC0_0001;
/// Pinned mainnet genesis id.
pub const MAINNET_GENESIS_ID: &str =
    "738bb68601a098ef8b43da612ea0ffd414ddccbb2d5372c822780c050f2991bd";

/// Decode a `bbc1…` mainnet address.
pub fn decode_mainnet(s: &str) -> Result<Address, bbc_crypto::CryptoError> {
    Address::decode(s, Network::Mainnet)
}

/// Encode a 32-byte address as `bbc1…`.
pub fn encode_mainnet(addr: &Address) -> String {
    addr.encode(Network::Mainnet)
}

/// Decode and re-encode so stored keys always use the canonical lowercase form.
pub fn canonical_mainnet(s: &str) -> Result<(Address, String), bbc_crypto::CryptoError> {
    let addr = decode_mainnet(s)?;
    Ok((addr, encode_mainnet(&addr)))
}

/// Whether `addr` is the all-zero address rejected by `pool-payout`.
pub fn is_zero_address(addr: &Address) -> bool {
    addr.0 == [0u8; 32]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_mainnet_prefix() {
        let a = Address([0x42; 32]);
        let s = encode_mainnet(&a);
        assert!(s.starts_with("bbc1"));
        assert_eq!(decode_mainnet(&s).unwrap(), a);
        assert!(decode_mainnet("tbbc1qqqq").is_err());
    }

    #[test]
    fn canonical_roundtrip_and_zero() {
        let a = Address([0x42; 32]);
        let s = encode_mainnet(&a);
        let (decoded, canonical) = canonical_mainnet(&s).unwrap();
        assert_eq!(decoded, a);
        assert_eq!(canonical, s);
        assert!(is_zero_address(&Address([0u8; 32])));
        assert!(!is_zero_address(&a));
    }
}
