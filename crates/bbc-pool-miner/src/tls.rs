//! TLS helpers for the Stratum client.

use rustls::ClientConfig;
use std::path::Path;
use std::sync::Arc;

/// Build a rustls client config. A PEM path pins that CA/cert; otherwise Mozilla roots.
#[allow(deprecated)]
pub fn client_config(ca: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    if let Some(path) = ca {
        let f = std::fs::File::open(path).map_err(|e| format!("tls ca: {e}"))?;
        let mut rd = std::io::BufReader::new(f);
        for cert in rustls_pemfile::certs(&mut rd) {
            let cert = cert.map_err(|e| format!("tls ca parse: {e}"))?;
            roots.add(cert).map_err(|e| format!("tls root: {e}"))?;
        }
        if roots.is_empty() {
            return Err("tls ca file contained no certificates".into());
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let cfg = ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Host portion of `host:port` (IPv6 in brackets is supported).
pub fn pool_host(pool: &str) -> String {
    if let Some(rest) = pool.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(pool).to_string();
    }
    pool.rsplit_once(':')
        .map(|(h, _)| h.to_string())
        .unwrap_or_else(|| pool.to_string())
}
