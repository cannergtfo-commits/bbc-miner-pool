//! Load an ML-DSA-65 seed from a file. Keys never come from argv.

use bbc_crypto::sig::signing::MlDsa65Keypair;
use std::path::Path;

/// Read a 32-byte seed: raw 32 bytes, or 64 hex digits (optional trailing newline).
pub fn load_keypair(path: &Path) -> Result<MlDsa65Keypair, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read key file: {e}"))?;
    let seed = parse_seed(&bytes)?;
    Ok(MlDsa65Keypair::from_seed(&seed))
}

fn parse_seed(bytes: &[u8]) -> Result<[u8; 32], String> {
    if bytes.len() == 32 {
        let mut s = [0u8; 32];
        s.copy_from_slice(bytes);
        return Ok(s);
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "key file must be 32 raw bytes or 64 hex digits")?
        .trim();
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("key file must be 32 raw bytes or 64 hex digits".into());
    }
    let decoded = hex::decode(text).map_err(|_| "bad key hex")?;
    decoded
        .try_into()
        .map_err(|_| "key file must decode to 32 bytes".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_raw() {
        let raw = [7u8; 32];
        assert_eq!(parse_seed(&raw).unwrap(), raw);
        let hex = hex::encode(raw);
        assert_eq!(parse_seed(hex.as_bytes()).unwrap(), raw);
        assert!(parse_seed(b"not-a-key").is_err());
    }
}
