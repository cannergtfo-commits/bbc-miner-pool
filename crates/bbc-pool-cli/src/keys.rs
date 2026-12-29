//! Load an ML-DSA-65 seed from a file. Keys never come from argv.

use bbc_crypto::sig::signing::MlDsa65Keypair;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

/// Create a BBCKEYS1 keystore. Prints nothing secret.
pub fn create_keystore(out: &Path, password_file: &Path) -> Result<(), String> {
    check_key_permissions(password_file)?;
    if out.exists() {
        return Err("keystore already exists".into());
    }
    let password = Zeroizing::new(std::fs::read(password_file).map_err(|e| e.to_string())?);
    let password = trim_nl(&password);
    if password.len() < 12 {
        return Err("password must be at least 12 characters".into());
    }
    let kp = MlDsa65Keypair::generate().map_err(|e| e.to_string())?;
    let blob = bbc_crypto::keystore::encrypt_seed(
        &kp.secret_seed(),
        password,
        bbc_crypto::keystore::KdfParams::DEFAULT,
    )
    .map_err(|e| e.to_string())?;
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(out, blob).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(out, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Decrypt a BBCKEYS1 keystore.
pub fn load_keystore(path: &Path, password_file: &Path) -> Result<MlDsa65Keypair, String> {
    check_key_permissions(path)?;
    check_key_permissions(password_file)?;
    let blob = std::fs::read(path).map_err(|e| format!("read keystore: {e}"))?;
    let password = Zeroizing::new(std::fs::read(password_file).map_err(|e| e.to_string())?);
    let seed = bbc_crypto::keystore::decrypt_seed(&blob, trim_nl(&password))
        .map_err(|_| "wrong password (or the keystore is damaged)".to_string())?;
    Ok(MlDsa65Keypair::from_seed(seed.expose()))
}

fn trim_nl(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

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
            "bbc-cli-key-{}-{}.seed",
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
