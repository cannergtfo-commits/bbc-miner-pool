//! Thin Stratum pool miner. Connects to the pool, mines the assigned nonce partition,
//! and submits shares. The payout address is a `bbc1…` account; the miner holds no key
//! unless the optional wallet commands are used.

use bbc_pool_miner::wallet::{
    DEFAULT_EXPLORER, confirm_tty, create_wallet, find_keystore, read_password, receive, send,
};
use bbc_pool_miner::wallet_rpc::{DEFAULT_PUBLIC_RPC, SendRpc};
use bbc_pool_miner::{
    MinerConfig, MinerPrefs, SessionControl, Telemetry, default_data_dir, load_prefs, parse_usage,
    prefs_path, run_session, save_prefs,
};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "bbc-pool-miner",
    about = "BBC Stratum pool miner",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    /// Pool host:port. Pool #1 (0% fee): pool.blazarforce.net:3333 for GPU or
    /// pool.blazarforce.net:3334 for CPU. Pool #2 (0.1% fee):
    /// pool2.blazarforce.net:3335 for GPU or pool2.blazarforce.net:3336 for CPU.
    #[arg(long, default_value = "127.0.0.1:3333")]
    pool: String,
    /// Mainnet payout address (`bbc1…`). Required to mine; unused by wallet commands.
    #[arg(long)]
    address: Option<String>,
    /// Worker name suffix.
    #[arg(long, default_value = "cpu0")]
    worker: String,
    /// cpu | cuda | opencl
    #[arg(long, default_value = "cpu")]
    backend: String,
    /// CPU threads.
    #[arg(long, default_value_t = 1)]
    threads: usize,
    /// GPU device index (`bbc-pool-miner-ui` lists OpenCL devices in this order).
    #[arg(long, default_value_t = 0)]
    device: usize,
    /// Enable TLS to the pool.
    #[arg(long, default_value_t = false)]
    tls: bool,
    /// Optional CA/cert PEM for TLS. When omitted, TLS uses the Mozilla root store.
    #[arg(long)]
    tls_ca: Option<PathBuf>,
    /// Nonces hashed per inner loop.
    #[arg(long, default_value_t = 32)]
    batch: u64,
    /// GPU usage percent (1-100). Default: saved setting, or 100.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    gpu_usage: Option<u8>,
    /// CPU usage percent (1-100). Default: saved setting, or 100.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    cpu_usage: Option<u8>,
    /// Directory for saved usage prefs and optional wallets.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Create an encrypted wallet. Mining can still use only `--address`.
    Wallet {
        #[command(subcommand)]
        cmd: WalletCmd,
    },
    /// Show the wallet address and balance.
    Receive {
        /// Node RPC: the public HTTPS node, a local node (http://127.0.0.1:8645/rpc), or another https:// node.
        #[arg(long, default_value = DEFAULT_PUBLIC_RPC)]
        rpc: String,
        /// Wallet address when several keystores exist.
        #[arg(long)]
        from: Option<String>,
        /// Directory holding `wallets/`.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Alias for `receive`.
    Address {
        /// Node RPC: the public HTTPS node, a local node (http://127.0.0.1:8645/rpc), or another https:// node.
        #[arg(long, default_value = DEFAULT_PUBLIC_RPC)]
        rpc: String,
        /// Wallet address when several keystores exist.
        #[arg(long)]
        from: Option<String>,
        /// Directory holding `wallets/`.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Send BBC from the local wallet.
    Send {
        /// Destination `bbc1…` address.
        #[arg(long)]
        to: String,
        /// Amount in BBC (up to 18 decimals).
        #[arg(long)]
        amount: String,
        /// Node RPC: the public HTTPS node, a local node (http://127.0.0.1:8645/rpc), or another https:// node.
        #[arg(long, default_value = DEFAULT_PUBLIC_RPC)]
        rpc: String,
        /// Wallet address when several keystores exist.
        #[arg(long)]
        from: Option<String>,
        /// Skip the confirmation prompt.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Read the wallet password from the first line of stdin.
        #[arg(long, default_value_t = false)]
        password_stdin: bool,
        /// Do not poll confirmations after broadcast.
        #[arg(long, default_value_t = false)]
        no_wait: bool,
        /// Explorer origin.
        #[arg(long, default_value = DEFAULT_EXPLORER)]
        explorer: String,
        /// Directory holding `wallets/`.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum WalletCmd {
    /// Create a new encrypted keystore.
    Create {
        /// Read the wallet password from the first line of stdin.
        #[arg(long, default_value_t = false)]
        password_stdin: bool,
        /// Directory holding `wallets/`.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

fn main() {
    if !bbc_pool_miner::harden_dll_search() {
        eprintln!("warning: {}", bbc_pool_miner::DLL_HARDEN_FAILED);
    }
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn data_dir(cli_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    cli_dir
        .or_else(default_data_dir)
        .ok_or_else(|| "cannot determine the miner data directory; pass --data-dir".into())
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    match cli.cmd {
        Some(Cmd::Wallet {
            cmd:
                WalletCmd::Create {
                    password_stdin,
                    data_dir: dir,
                },
        }) => {
            let data = data_dir(dir.or(cli.data_dir))?;
            let password = read_password(password_stdin)?;
            let confirm = if password_stdin {
                password.clone()
            } else {
                eprint!("Confirm password: ");
                read_password(false)?
            };
            if *password != *confirm {
                return Err("the two passwords do not match".into());
            }
            let (address, path) = create_wallet(&data, &password)?;
            println!("address: {address}");
            println!("keystore: {}", path.display());
            println!(
                "Back up the keystore and the password separately. Mining can still use only --address."
            );
            Ok(())
        }
        Some(Cmd::Receive {
            rpc,
            from,
            data_dir: dir,
        })
        | Some(Cmd::Address {
            rpc,
            from,
            data_dir: dir,
        }) => {
            let data = data_dir(dir.or(cli.data_dir))?;
            struct InvalidNode(String);
            impl bbc_pool_miner::wallet::NodeRpc for InvalidNode {
                fn call(
                    &self,
                    _method: &str,
                    _params: serde_json::Value,
                ) -> Result<serde_json::Value, String> {
                    Err(self.0.clone())
                }
            }
            let client = SendRpc::parse(&rpc);
            let invalid;
            let valid_or_invalid: &dyn bbc_pool_miner::wallet::NodeRpc = match &client {
                Ok(c) => c,
                Err(e) => {
                    invalid = InvalidNode(e.clone());
                    &invalid
                }
            };
            let text = receive(Some(valid_or_invalid), &data, from.as_deref())?;
            print!("{text}");
            Ok(())
        }
        Some(Cmd::Send {
            to,
            amount,
            rpc,
            from,
            yes,
            password_stdin,
            no_wait,
            explorer,
            data_dir: dir,
        }) => {
            let data = data_dir(dir.or(cli.data_dir))?;
            let _ = find_keystore(&data, from.as_deref())?;
            let client = SendRpc::parse(&rpc)?;
            let password = read_password(password_stdin)?;
            let text = send(
                &client,
                &data,
                from.as_deref(),
                &to,
                &amount,
                &password,
                yes,
                explorer.trim_end_matches('/'),
                &mut confirm_tty,
                !no_wait,
            )?;
            print!("{text}");
            Ok(())
        }
        None => mine(cli),
    }
}

fn mine(cli: Cli) -> Result<(), String> {
    let address = cli
        .address
        .ok_or("--address is required to mine (wallet commands are optional)")?;
    let data = cli.data_dir.clone().or_else(default_data_dir);
    let saved = data
        .as_ref()
        .map(|dir| load_prefs(&prefs_path(dir)))
        .unwrap_or_default();
    let gpu_usage = match cli.gpu_usage {
        Some(v) => parse_usage(u32::from(v))?,
        None => saved.gpu_usage,
    };
    let cpu_usage = match cli.cpu_usage {
        Some(v) => parse_usage(u32::from(v))?,
        None => saved.cpu_usage,
    };
    if let Some(dir) = &data {
        let _ = save_prefs(
            &prefs_path(dir),
            &MinerPrefs {
                gpu_usage,
                cpu_usage,
            },
        );
    }
    let cfg = MinerConfig {
        pool: cli.pool,
        address,
        worker: cli.worker,
        backend: cli.backend,
        threads: cli.threads,
        device: cli.device,
        tls: cli.tls,
        tls_ca: cli.tls_ca,
        batch: cli.batch,
        gpu_usage,
        cpu_usage,
    };
    cfg.validate()?;
    eprintln!(
        "GPU usage {}% · CPU usage {}%",
        cfg.gpu_usage, cfg.cpu_usage
    );
    let control = SessionControl::new();
    let telemetry = Telemetry::new(&cfg);
    let tel = telemetry.clone();
    std::thread::spawn(move || {
        let mut last = 0usize;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let logs = tel.logs();
            for ev in logs.iter().skip(last) {
                eprintln!("[{}] {}", ev.level, ev.msg);
            }
            last = logs.len();
            let snap = tel.snapshot();
            if let Some(fee) = &snap.pool_fee_percent {
                eprintln!(
                    "hashrate {:.2} H/s · GPU {}% · CPU {}% · pool fee {fee}%",
                    snap.hashrate, snap.gpu_usage, snap.cpu_usage
                );
            }
            if matches!(snap.state.as_str(), "stopped" | "idle" | "error") {
                break;
            }
        }
    });
    run_session(cfg, control, telemetry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("cli")
    }

    #[test]
    fn cli_parses_gpu_and_cpu_usage_flags() {
        let cli = parse(&[
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "65",
            "--cpu-usage",
            "30",
        ]);
        assert_eq!(cli.gpu_usage, Some(65));
        assert_eq!(cli.cpu_usage, Some(30));
        let omitted = parse(&[
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
        ]);
        assert_eq!(omitted.gpu_usage, None);
        assert_eq!(omitted.cpu_usage, None);
        assert!(omitted.cmd.is_none());
    }

    #[test]
    fn cli_rejects_usage_outside_1_to_100() {
        let low = Cli::try_parse_from([
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "0",
        ]);
        assert!(low.is_err());
        let one = parse(&[
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "1",
        ]);
        assert_eq!(one.gpu_usage, Some(1));
        let preset = parse(&[
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "25",
        ]);
        assert_eq!(preset.gpu_usage, Some(25));
        let high = Cli::try_parse_from([
            "bbc-pool-miner",
            "--address",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--gpu-usage",
            "101",
        ]);
        assert!(high.is_err());
    }

    #[test]
    fn wallet_subcommands_do_not_require_mine_address() {
        let recv = parse(&["bbc-pool-miner", "receive"]);
        assert!(matches!(recv.cmd, Some(Cmd::Receive { .. })));
        let send = parse(&[
            "bbc-pool-miner",
            "send",
            "--to",
            "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
            "--amount",
            "1.5",
        ]);
        assert!(matches!(send.cmd, Some(Cmd::Send { .. })));
    }

    #[test]
    fn wallet_commands_default_to_public_rpc_and_keep_overrides() {
        for command in ["receive", "address", "send"] {
            let mut base = vec!["bbc-pool-miner", command];
            if command == "send" {
                base.extend([
                    "--to",
                    "bbc1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmql8k8",
                    "--amount",
                    "1",
                ]);
            }
            let rpc = |args: &[&str]| match parse(args).cmd {
                Some(
                    Cmd::Receive { rpc, .. } | Cmd::Address { rpc, .. } | Cmd::Send { rpc, .. },
                ) => rpc,
                _ => String::new(),
            };
            assert_eq!(rpc(&base), "https://rpc.blazarforce.net/rpc");
            for custom in ["http://127.0.0.1:8645/rpc", "https://node.example.com/rpc"] {
                let mut args = base.clone();
                args.extend(["--rpc", custom]);
                assert_eq!(rpc(&args), custom);
                assert!(SendRpc::parse(custom).is_ok());
            }
        }
    }

    #[test]
    fn omitted_cli_usage_loads_saved_prefs() {
        let dir =
            std::env::temp_dir().join(format!("bbc-pool-miner-cli-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        save_prefs(
            &prefs_path(&dir),
            &MinerPrefs {
                gpu_usage: 65,
                cpu_usage: 30,
            },
        )
        .unwrap();
        let loaded = load_prefs(&prefs_path(&dir));
        assert_eq!(loaded.gpu_usage, 65);
        assert_eq!(loaded.cpu_usage, 30);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
