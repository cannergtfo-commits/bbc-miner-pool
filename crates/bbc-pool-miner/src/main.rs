//! Thin Stratum pool miner. Connects to the pool, mines the assigned nonce partition,
//! and submits shares. The payout address is a `bbc1…` account; the miner holds no key.

mod backend;

use backend::{CpuBackend, GpuBackendStub, MineBackend};
use bbc_crypto::Hash32;
use bbc_pool_protocol::difficulty::{hash_meets_target, parse_target_hex, share_target};
use bbc_pool_protocol::stratum::{JobNotify, StratumRequest, encode_line};
use bbc_pool_protocol::{decode_mainnet, nonce};
use clap::Parser;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(name = "bbc-pool-miner", about = "BBC Stratum pool miner")]
struct Cli {
    /// Pool host:port.
    #[arg(long, default_value = "127.0.0.1:3333")]
    pool: String,
    /// Mainnet payout address (`bbc1…`).
    #[arg(long)]
    address: String,
    /// Worker name suffix.
    #[arg(long, default_value = "cpu0")]
    worker: String,
    /// cpu | cuda | opencl
    #[arg(long, default_value = "cpu")]
    backend: String,
    /// Enable TLS to the pool.
    #[arg(long, default_value_t = false)]
    tls: bool,
    /// Optional CA/cert PEM for TLS (otherwise the platform verifier is not used; a
    /// pinned pool cert file may be supplied).
    #[arg(long)]
    tls_ca: Option<std::path::PathBuf>,
    /// Nonces hashed per inner loop.
    #[arg(long, default_value_t = 32)]
    batch: u64,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    decode_mainnet(&cli.address).map_err(|e| e.to_string())?;
    let backend: Box<dyn MineBackend> = match cli.backend.as_str() {
        "cpu" => Box::new(CpuBackend::new()?),
        "cuda" | "opencl" => Box::new(GpuBackendStub),
        other => return Err(format!("unknown backend {other}")),
    };

    let stream = TcpStream::connect(&cli.pool).map_err(|e| format!("connect pool: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    if cli.tls {
        return run_tls(cli, backend, stream);
    }
    run_io(cli, backend, stream)
}

#[allow(deprecated)]
fn run_tls(cli: Cli, backend: Box<dyn MineBackend>, stream: TcpStream) -> Result<(), String> {
    let mut roots = rustls::RootCertStore::empty();
    if let Some(path) = &cli.tls_ca {
        let f = std::fs::File::open(path).map_err(|e| format!("tls ca: {e}"))?;
        let mut rd = std::io::BufReader::new(f);
        for cert in rustls_pemfile::certs(&mut rd) {
            let cert = cert.map_err(|e| format!("tls ca parse: {e}"))?;
            roots.add(cert).map_err(|e| format!("tls root: {e}"))?;
        }
    } else {
        return Err("TLS requires --tls-ca with the pool certificate PEM".into());
    }
    let cfg = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let host = pool_host(&cli.pool);
    let name = rustls::pki_types::ServerName::try_from(host)
        .map_err(|e| format!("tls name: {e}"))?
        .to_owned();
    let conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(|e| e.to_string())?;
    let tls = rustls::StreamOwned::new(conn, stream);
    run_io(cli, backend, tls)
}

fn run_io<S: Read + Write>(
    cli: Cli,
    mut backend: Box<dyn MineBackend>,
    stream: S,
) -> Result<(), String> {
    let mut writer = stream;
    // We need a reader that shares the stream. Use aBufReader after splitting is hard
    // for TLS. Drive request/response on one thread with a small state machine.
    let user = format!("{}.{}", cli.address, cli.worker);
    write_req(
        &mut writer,
        1,
        "mining.subscribe",
        vec![json!("bbc-pool-miner/0.1")],
    )?;
    let mut reader_buf = Vec::new();
    let _ = read_line(&mut writer, &mut reader_buf)?;
    write_req(
        &mut writer,
        2,
        "mining.authorize",
        vec![json!(user), json!("x")],
    )?;
    let _ = read_line(&mut writer, &mut reader_buf)?;

    let stop = AtomicBool::new(false);
    let mut difficulty = 1u64;
    let mut job: Option<JobNotify> = None;
    let mut cursor = 0u64;

    while !stop.load(Ordering::Relaxed) {
        // Non-blocking-ish: try to read a line with the socket timeout.
        match read_line_opt(&mut writer, &mut reader_buf) {
            Ok(Some(line)) => {
                handle_line(&line, &mut difficulty, &mut job, &mut cursor)?;
            }
            Ok(None) => {}
            Err(e) if e.contains("timed out") || e.contains("WouldBlock") => {}
            Err(e) => return Err(e),
        }
        let Some(j) = job.clone() else {
            continue;
        };
        let pre = parse_hash(&j.pow_preimage)?;
        let net = parse_target_hex(&j.target).ok_or("bad job target")?;
        let share = share_target(difficulty).0;
        // Shares use the easier of share target and ... actually share target is easier
        // (larger) than network target at low difficulty. Accept if value <= share target.
        let target = if share > net { share } else { net };
        if cursor < j.nonce_start || cursor >= j.nonce_start.saturating_add(j.nonce_count) {
            cursor = j.nonce_start;
        }
        let remain = j
            .nonce_start
            .saturating_add(j.nonce_count)
            .saturating_sub(cursor);
        let n = cli.batch.min(remain).max(1);
        let found = backend.search(&pre, j.height, cursor, n, target)?;
        cursor = cursor.wrapping_add(n);
        for c in found {
            if !nonce::contains(
                nonce::NonceRange {
                    prefix: nonce::prefix_of(j.nonce_start),
                    start: j.nonce_start,
                    count: j.nonce_count,
                },
                c.nonce,
            ) {
                continue;
            }
            let mix = hex::encode(c.mix.0);
            write_req(
                &mut writer,
                3,
                "mining.submit",
                vec![
                    json!(user),
                    json!(j.job_id),
                    json!(c.nonce.to_string()),
                    json!(mix),
                ],
            )?;
            if hash_meets_target(c.value, net) {
                eprintln!("found network-target candidate nonce={}", c.nonce);
            }
        }
    }
    Ok(())
}

fn handle_line(
    line: &str,
    difficulty: &mut u64,
    job: &mut Option<JobNotify>,
    cursor: &mut u64,
) -> Result<(), String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("stratum json: {e}"))?;
    if let Some(method) = v.get("method").and_then(Value::as_str) {
        let params = v
            .get("params")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match method {
            "mining.notify" => {
                if let Some(n) = JobNotify::from_params(&params) {
                    *cursor = n.nonce_start;
                    *job = Some(n);
                }
            }
            "mining.set_difficulty" => {
                if let Some(d) = params.first().and_then(|x| {
                    x.as_u64()
                        .or_else(|| x.as_f64().map(|f| f as u64))
                        .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                }) {
                    *difficulty = d.max(1);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn write_req<W: Write>(w: &mut W, id: u64, method: &str, params: Vec<Value>) -> Result<(), String> {
    let req = StratumRequest {
        id: Some(json!(id)),
        method: method.into(),
        params,
    };
    let line = encode_line(&req).map_err(|e| e.to_string())?;
    w.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())
}

fn read_line<S: Read>(s: &mut S, scratch: &mut Vec<u8>) -> Result<String, String> {
    loop {
        if let Some(line) = take_line(scratch) {
            return Ok(line);
        }
        let mut tmp = [0u8; 1024];
        let n = s.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("pool closed the connection".into());
        }
        scratch.extend_from_slice(&tmp[..n]);
        if scratch.len() > 1024 * 1024 {
            return Err("stratum line too long".into());
        }
    }
}

fn read_line_opt<S: Read>(s: &mut S, scratch: &mut Vec<u8>) -> Result<Option<String>, String> {
    if let Some(line) = take_line(scratch) {
        return Ok(Some(line));
    }
    let mut tmp = [0u8; 1024];
    match s.read(&mut tmp) {
        Ok(0) => Err("pool closed the connection".into()),
        Ok(n) => {
            scratch.extend_from_slice(&tmp[..n]);
            Ok(take_line(scratch))
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::TimedOut
                || e.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Ok(None)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn take_line(scratch: &mut Vec<u8>) -> Option<String> {
    if let Some(i) = scratch.iter().position(|b| *b == b'\n') {
        let line = scratch.drain(..=i).collect::<Vec<_>>();
        let s = String::from_utf8_lossy(&line).trim().to_string();
        Some(s)
    } else {
        None
    }
}

fn pool_host(pool: &str) -> String {
    if let Some(rest) = pool.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(pool).to_string();
    }
    pool.rsplit_once(':')
        .map(|(h, _)| h.to_string())
        .unwrap_or_else(|| pool.to_string())
}

fn parse_hash(s: &str) -> Result<Hash32, String> {
    let h = s.strip_prefix("0x").unwrap_or(s);
    let b = hex::decode(h).map_err(|_| "bad hash hex")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| "hash must be 32 bytes")?;
    Ok(Hash32(arr))
}
