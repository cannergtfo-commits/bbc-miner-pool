//! `bbc-pool-miner-ui`: loopback pool-miner app matching the BBC Miner visual identity.

use bbc_pool_miner_ui::server::{ServeConfig, serve};
use bbc_pool_miner_ui::{VERSION, settings};
use std::path::PathBuf;

const HELP: &str = "\
BBC Pool Miner (Blazar Bot Chain): desktop pool-mining app

USAGE:
  bbc-pool-miner-ui [--port N] [--data-dir PATH] [--no-browser]

Starts a private web page on 127.0.0.1 (this PC only) and opens it in your browser.
  --port N          listen on this port (default: a free one, chosen at random)
  --data-dir PATH   where settings live
  --no-browser      do not open the browser; open the printed address yourself
  --version, --help
";

fn main() {
    if !bbc_pool_miner::harden_dll_search() {
        eprintln!("warning: {}", bbc_pool_miner::DLL_HARDEN_FAILED);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut port: u16 = 0;
    let mut data: Option<PathBuf> = None;
    let mut open = true;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => {
                println!("{HELP}");
                return;
            }
            "--version" | "-V" => {
                println!("bbc-pool-miner-ui {VERSION}");
                return;
            }
            "--no-browser" => open = false,
            "--port" => match it.next().and_then(|v| v.parse().ok()) {
                Some(p) => port = p,
                None => return usage("--port needs a number"),
            },
            "--data-dir" => match it.next() {
                Some(p) => data = Some(PathBuf::from(p)),
                None => return usage("--data-dir needs a path"),
            },
            other => return usage(&format!("unknown option {other}")),
        }
    }
    let Some(data) = data.or_else(settings::default_data_dir) else {
        eprintln!("Cannot find a folder for settings. Pass --data-dir PATH.");
        std::process::exit(2);
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start: {e}");
            std::process::exit(1);
        }
    };
    let cfg = ServeConfig {
        port,
        data,
        open_browser: open,
    };
    if let Err(e) = rt.block_on(serve(cfg)) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn usage(msg: &str) {
    eprintln!("{msg}\n\n{HELP}");
    std::process::exit(2);
}
