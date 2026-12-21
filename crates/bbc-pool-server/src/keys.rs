//! Load an ML-DSA-65 seed from a file. Keys never come from argv or logs.

use bbc_crypto::sig::signing::MlDsa65Keypair;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

/// Read a 32-byte seed: raw 32 bytes, or 64 hex digits (optional trailing newline).
pub fn load_keypair(path: &Path) -> Result<MlDsa65Keypair, String> {
    check_key_permissions(path)?;
    let bytes = Zeroizing::new(std::fs::read(path).map_err(|e| format!("read key file: {e}"))?);
    let mut seed = Zeroizing::new(parse_seed(&bytes)?);
    let kp = MlDsa65Keypair::from_seed(&seed);
    seed.zeroize();
    Ok(kp)
}

fn check_key_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|e| format!("stat key file: {e}"))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err("key file must be mode 0600 (no group/world permissions)".into());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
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
    let decoded = Zeroizing::new(hex::decode(text).map_err(|_| "bad key hex")?);
    decoded
        .as_slice()
        .try_into()
        .map_err(|_| "key file must decode to 32 bytes".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_key(mode: u32, contents: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bbc-pool-key-{}-{}.seed",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let _ = mode;
        path
    }

    #[test]
    fn parses_hex_and_raw() {
        let raw = [7u8; 32];
        assert_eq!(parse_seed(&raw).unwrap(), raw);
        let hex = hex::encode(raw);
        assert_eq!(parse_seed(hex.as_bytes()).unwrap(), raw);
        assert!(parse_seed(b"not-a-key").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_group_readable_key() {
        let path = tmp_key(0o644, &[9u8; 32]);
        let err = load_keypair(&path).unwrap_err();
        assert!(err.contains("0600"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn loads_owner_only_key() {
        let path = tmp_key(0o600, &[9u8; 32]);
        load_keypair(&path).unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
