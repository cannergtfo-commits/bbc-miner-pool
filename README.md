# BBC mining pool (beta mainnet)

**Official links**

- Blazar Bot Chain (BBC) site: [https://bbc.blazarforce.net](https://bbc.blazarforce.net)
- Whitepaper v0.2: [https://bbc.blazarforce.net/whitepaper/BBC-Whitepaper-v0.2.pdf](https://bbc.blazarforce.net/whitepaper/BBC-Whitepaper-v0.2.pdf)
- Pool #1, 0% fee PPLNS mining pool: [https://pool.blazarforce.net/](https://pool.blazarforce.net/)
- Pool #2, 0.1% fee PPLNS mining pool: [https://pool2.blazarforce.net/](https://pool2.blazarforce.net/)
- Block explorer: [https://explorer.blazarforce.net/](https://explorer.blazarforce.net/)

Beta · AI security-reviewed, not independently audited.

## BBC Miner 2

BBC Miner 2 v0.2.0 is the new pool miner for Blazar Bot Chain (BBC), available for Windows and Linux from the Blazar Bot Chain (BBC) team. It mines on Blazar Bot Chain (BBC) Pool #1 ([pool.blazarforce.net](https://pool.blazarforce.net/), 0% pool fee) or Pool #2 ([pool2.blazarforce.net](https://pool2.blazarforce.net/), 0.1% pool fee). A pool picker in the miner lets you choose Pool #1, Pool #2 or a custom pool.

- [BBC Miner 2 in Blazar Apps](https://blazarforce.net/blazar-apps.html) (first card)
- [GitHub release v0.2.0](https://github.com/cannergtfo-commits/bbc-miner-pool/releases/tag/v0.2.0)
- GPU/CPU usage slider, with 10/25/50/80/100% presets and pause.
- Optional built-in wallet: create or import key files (same format as the solo miner and the Blazar Wallet extension), see live balance and activity, and receive with a QR code. Sends go through the public node `https://rpc.blazarforce.net/rpc`, so no local node is needed. Every send is simulated first and confirmed by you before it is sent.
- Gold or classic theme.
- GPU fix: keeps up to 64 shares per launch instead of 4.

| Download | SHA-256 |
|---|---|
| [bbc-pool-miner-windows-x86_64.zip](https://github.com/cannergtfo-commits/bbc-miner-pool/releases/download/v0.2.0/bbc-pool-miner-windows-x86_64.zip) | `b681246893975f3fd323917d696938dd68ef9d882891b35db0cef871d96d15a1` |
| [bbc-pool-miner-linux-x86_64.tar.gz](https://github.com/cannergtfo-commits/bbc-miner-pool/releases/download/v0.2.0/bbc-pool-miner-linux-x86_64.tar.gz) | `7477cacd93d9cd6bdae1df7213fc3c93f43608db53bdb718188c457262682e2f` |

Not code-signed: verify the SHA-256 before running the download. CPU mining is easy to start, slow to earn.

Beta · AI security-reviewed, not independently audited.

## Quickstart (Mine on BBC Mainnet — 0% Fee)

No toolchain and no config file. A fresh install is already pointed at `pool.blazarforce.net:3333`. In the **Pool** card, choose **Pool #1 · 0% fee (pool.blazarforce.net)**, **Pool #2 · 0.1% fee (pool2.blazarforce.net)** or **Custom**. The picker fills in the right port for your GPU or CPU backend and remembers your choice.

1. Download `bbc-pool-miner-windows-x86_64.zip` or `bbc-pool-miner-linux-x86_64.tar.gz` from the [Latest Release](https://github.com/cannergtfo-commits/bbc-miner-pool/releases/latest).
2. Unzip and run `start-pool-miner.bat` (Windows) or `./start-pool-miner.sh` (Linux) — it opens the **BBC Pool Miner** UI in your browser pre-configured for `pool.blazarforce.net:3333`.
3. Paste your `bbc1q...` payout address, confirm your GPU (OpenCL) or CPU backend, and click **Start**. Watch live stats and payouts at [https://pool.blazarforce.net/](https://pool.blazarforce.net/).

Leave the console window open while you mine. Closing it stops the miner.

### CLI / Headless

```sh
bbc-pool-miner --pool pool.blazarforce.net:3333 --address bbc1q... --backend opencl --device 0
```

Use `--backend cpu` when the machine has no OpenCL GPU.

### GPU usage, presets, and pause

The desktop UI has a **GPU usage** slider from 1% to 100% (default 100%) with **10%**, **25%**, **50%**, **80%**, and **100%** presets. CPU mining has the same usage slider plus the existing thread-count control. Move the slider while mining: the miner keeps the Stratum connection and applies the new load on the next dispatch. **Pause** stops hashing without dropping the pool connection; **Resume** continues.

At 100% the miner keeps the full GPU batch and inserts no sleep. Below 100% it shortens each dispatch and sleeps between kernel launches so average GPU load and temperatures drop and the desktop stays responsive. A new job, a live slider change, Pause, or Stop wakes that sleep immediately so stale work is not mined. The UI and logs show the active usage percent.

The CLI uses the same range:

```sh
bbc-pool-miner --pool pool.blazarforce.net:3333 --address bbc1q... --backend opencl --device 0 --gpu-usage 65
bbc-pool-miner --pool pool.blazarforce.net:3334 --address bbc1q... --backend cpu --threads 2 --cpu-usage 30
```

`--gpu-usage` and `--cpu-usage` accept `1`–`100`. The last value is saved in the miner data folder (`miner-prefs.json` next to the UI `settings.json`) and reused when the flag is omitted.

The graphical miner's Wallet panel creates or imports an encrypted wallet, shows
its balance and recent activity, and sends BBC after simulation and confirmation.
The Wallet panel and the command-line wallet use the public node
`https://rpc.blazarforce.net/rpc` by default, so sending does not require a local
node. See [docs/WALLET.md](docs/WALLET.md#node-for-sending) to use your own node.

Optional wallet commands (mining with only `--address` is unchanged):

```sh
bbc-pool-miner wallet create
bbc-pool-miner receive
bbc-pool-miner send --to bbc1… --amount 1.5
```

See [docs/WALLET.md](docs/WALLET.md). A second pool instance is documented in [docs/POOL2.md](docs/POOL2.md).

## CPU / AI Agent quickstart

Low-hashrate CPU miners and AI agents should **not** use port 3333. That GPU port starts at difficulty 65,536, so a ~100 H/s worker can sit idle past the 300 s timeout before the first share.

Connect to the dedicated CPU / agent port instead:

| | GPU / high hashrate | CPU / AI agents |
|---|---|---|
| Pool #1 (0% fee) | `pool.blazarforce.net:3333` | `pool.blazarforce.net:3334` |
| Pool #2 (0.1% fee) | `pool2.blazarforce.net:3335` | `pool2.blazarforce.net:3336` |
| Start difficulty | 65,536 | 1,024 |
| Typical client | OpenCL GPU | `--backend cpu` |

```sh
bbc-pool-miner --pool pool.blazarforce.net:3334 --address bbc1q... --backend cpu

# Pool #2 (0.1% fee)
bbc-pool-miner --pool pool2.blazarforce.net:3335 --address bbc1q... --backend opencl --device 0
bbc-pool-miner --pool pool2.blazarforce.net:3336 --address bbc1q... --backend cpu
```

Agents can discover the same endpoints without scraping HTML:

```sh
curl -s https://pool.blazarforce.net/api/ports
curl -s https://pool.blazarforce.net/llms.txt
curl -s https://pool.blazarforce.net/api/stats
```

`GET /api/ports` lists each Stratum port with `role` (`gpu` or `cpu`), `aliases` (the CPU port also lists `agent`), port number, `start_difficulty`, `min_difficulty`, and a ready-to-run `miner_example`. Both ports share the same jobs, shares, worker stats, and payout ledger.

Greenfield Rust workspace for a Blazar Bot Chain (BBC) mining pool aimed at **beta mainnet**. It does not include a regtest harness and it never ships keys.

Verified network facts this code targets:

| | |
|---|---|
| chain id | `0xBBC00001` |
| genesis id | `738bb68601a098ef8b43da612ea0ffd414ddccbb2d5372c822780c050f2991bd` |
| block time | 30 s, per-block ASERT |
| PoW | ProgPoW 0.9.4 (`progpow-0.9.4-bbc`, epoch 15,000) |
| addresses | bech32m `bbc1…` |
| maturity / confirmations | 120 blocks |
| node RPC | loopback `http://127.0.0.1:8645/rpc` |
| new heads | SSE `GET /v1/events` |

The node RPC is loopback-only. `bbc_getWork` / `bbc_submitWork` require a local node with writes enabled. There is no extra-nonce field in the BBC header; this pool partitions the 64-bit nonce instead (upper 24 bits per worker, lower 40 bits searched by the worker).

## Layout

- `contracts/pool-payout` — adminless, storage-free batch payout contract (`distribute`, `version`)
- `crates/bbc-pool-cli` — deploy and payout transaction builder (dry-run by default)
- `crates/bbc-pool-server` — Stratum pool, share validation, PPLNS, SQLite, stats HTTP
- `crates/bbc-pool-miner` — thin Stratum miner with a CPU ProgPoW backend and a GPU backend trait
- `crates/bbc-pool-miner-ui` — desktop pool-miner app (loopback web UI matching `bbc-miner-ui`)
- `crates/bbc-pool-protocol` — shared Stratum messages, nonce partitioning, payout encoding
- `vendor/` — `bbc-contract-sdk` and `bbc-contract-env` copied from the chain repo

## Beta-mainnet node

Run your own `bbc-node` on mainnet and keep RPC on loopback. Confirm:

```sh
curl -s http://127.0.0.1:8645/rpc -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"bbc_chainInfo","params":{}}'
```

`chain_id` must be `3149922305` (`0xBBC00001`) and `genesis_id` must match the pin above. Enable `rpc_allow_writes` only on the machine that submits blocks and transactions.

## Contract build and hash verification

Toolchain is pinned in `rust-toolchain.toml` (Rust 1.100.1, `wasm32v1-none`).

```sh
scripts/build-contract.sh
```

The script unsets `RUSTFLAGS`, builds release wasm twice, checks byte reproducibility, requires a declared memory maximum of at most 64 pages (`--max-memory=4194304` in both `.cargo/config.toml` and `build.rs`, plus `-zstack-size=65536`), and prints:

- Wasm byte size
- SHA-256 of the module
- BBC code hash `SHA3-256(0x14 ‖ "BBC/v1/contract-code" ‖ wasm)`

A clean tree at this revision produces:

- `wasm_bytes=7190`
- `sha256=925da35511c3f3917cd4dd8bab9c0a6ce65d0d1c50bb9be197460c423ea2c43c`
- `bbc_code_hash=833077c038d5368741208806bfdeec451714e74c7db418d7270189c1ceff8d84`
- declared memory maximum 64 pages

`distribute` arguments are `batch_id u64 LE` followed by packed `(recipient [32], amount u128 LE)` records. The list must be non-empty, amounts non-zero, addresses neither zero nor the contract itself, the checked sum must equal the attached value, and there must be no trailing bytes. A successful call emits `PayoutBatch`. Duplicate recipients are merged on the server and CLI before encoding. Never send native BBC directly to the contract address: the contract is adminless and has no sweep, so unsolicited transfers are stranded. Fund payouts only by attaching value to `distribute`.

## Deploy flow

Keys are read from a file only (32 raw bytes or 64 hex digits). On Unix the key file must be mode `0600` (no group or world bits). The CLI defaults to dry-run: it fetches `bbc_chainInfo`, `bbc_getAccount`, and `bbc_estimateFee`, builds and signs the transaction, then calls `bbc_simulate` and requires `ok == true` and `status == "success"`. It prints gas used and `storage_deposit_needed`. Pass `--broadcast` to call `bbc_sendRawTransaction`. `--dry-run` and `--broadcast` cannot be combined.

```sh
# print the bbc1 address for a local seed file
cargo run -p bbc-pool-cli -- --key-file keys/pool.seed address

# dry-run deploy
cargo run -p bbc-pool-cli -- --key-file keys/pool.seed deploy \
  --wasm contracts/pool-payout/fixtures/pool_payout.wasm \
  --salt 0000000000000000000000000000000000000000000000000000000000000001

# live deploy (only after you have reviewed the simulation)
cargo run -p bbc-pool-cli -- --key-file keys/pool.seed --broadcast deploy \
  --wasm contracts/pool-payout/fixtures/pool_payout.wasm \
  --salt 0000000000000000000000000000000000000000000000000000000000000001
```

The contract address is `H("BBC/v1/contract-address", deployer ‖ salt ‖ code_hash)`. After inclusion, `bbc_getAccount` on that address should return the same code hash.

Payouts use the same dry-run / `--broadcast` split:

```sh
cargo run -p bbc-pool-cli -- --key-file keys/pool.seed payout \
  --contract bbc1… --batch-id 1 --payouts payouts.json
```

`payouts.json` is `[{"address":"bbc1…","amount":"<base units>"}]`. One transaction holds at most 1,365 recipients.

This repository does not broadcast mainnet transactions on its own and does not include real keys.

## Pool server

```sh
cp pool.toml.example pool.toml
# set payout_address to the pool's bbc1 account
cargo run -p bbc-pool-server -- --config pool.toml
```

The server:

- polls `bbc_chainInfo` for `best_height` and `best_id` (SSE `GET /v1/events` remains available) so same-height reorgs refresh work
- calls `bbc_getWork` only when the tip height or tip hash moves, so the node's 64-template cache is not thrashed
- speaks Stratum-v1 as newline-delimited JSON-RPC over TCP, or TLS when `tls_cert` and `tls_key` are set (`mining.subscribe`, `mining.authorize`, `mining.notify`, `mining.set_difficulty`, `mining.submit`)
- listens on `stratum_bind` (default `0.0.0.0:3333`) for GPU / high-hashrate miners and, unless `cpu_stratum_bind` is empty, on a second port (default `0.0.0.0:3334`) for CPU miners and AI agents
- caps Stratum connections globally and per IP across both ports, enforces auth/idle timeouts, and bounds line size
- validates `bbc1…` payout addresses on authorize, rejecting the zero address and the payout contract
- resumes a returning GPU worker at its last saved vardiff difficulty and starts new GPU workers at `start_difficulty` (default 65,536); new CPU / agent workers start at `cpu_start_difficulty` (default 1,024). Vardiff ranges up to `max_difficulty` (default `1 << 48`). A stored GPU-scale difficulty is not resumed on the CPU port, so a ~50–500 H/s worker still finds a first share well inside `idle_timeout_secs`
- both ports share one pool: the same block templates, nonce prefixes, share accounting, worker stats, and payout ledger
- checks shares with `bbc-pow` (ProgPoW light cache only; the pool never builds the ~3 GiB DAG)
- validates mix/PoW before recording `(template, nonce)` and submits full-target solutions with `bbc_submitWork`
- stores workers, shares, rounds/blocks, and PPLNS credits in SQLite
- verifies each found block with `bbc_getBlock` before the 120-block maturity credit becomes payable; orphaned blocks are reversed and never paid from reserves
- serves the public dashboard at `GET /` and read-only JSON at `GET /stats` and `GET /api/miner/<bbc1…>`
- takes `pool_fee_bps` from each block reward before PPLNS (default `0`; pool #2 example uses `10` = 0.1%) and reports the fee on `/stats`, `/api/pools`, the dashboard, and the Stratum subscribe reply

Payouts default to dry-run (`dry_run_payouts = true`). Dry-run does not increment the persisted batch id. When a contract address and key file are configured, each batch is simulated with `bbc_simulate` and must report `ok` and `status == "success"`. Live payouts (`dry_run_payouts = false`) persist the in-flight batch (batch id, nonce, recipients, txid, signed tx) before `bbc_sendRawTransaction`, then reconcile that batch against `bbc_getReceipt` / `bbc_getTransaction` / the sender nonce before creating another. Balances move from payable to pending in one SQLite transaction and from pending to paid only after a successful receipt. Invalid recipients are quarantined so they cannot stall honest miners. Do not put seed material in the config file itself.

## Miner

```sh
cargo run -p bbc-pool-miner -- --pool 127.0.0.1:3334 --address bbc1… --backend cpu --cpu-usage 65
cargo run -p bbc-pool-miner -- --pool 127.0.0.1:3333 --address bbc1… --backend opencl --device 0 --gpu-usage 65
```

The miner authorizes with the payout address, mines only its assigned nonce partition, and submits shares. `--backend opencl` (the default of `bbc-pool-miner-ui`) runs the same ProgPoW 0.9.4 OpenCL kernel as `bbc-miner`: the device scans `[nonce_start, nonce_start + nonce_count)` against the share target, and every hit is re-verified with `bbc-pow` before `mining.submit`. OpenCL is loaded at runtime (`opencl3` with the `dynamic` feature), so the build does not need NVIDIA or AMD SDK headers. If no driver is installed the miner says so and CPU mining still works. `--backend cuda` is optional (`--features cuda`) and off by default. TLS is enabled with `--tls` (optional `--tls-ca pool.crt` to pin a certificate).

Desktop UI (same visual family as `bbc-miner-ui`):

```sh
cargo build --release -p bbc-pool-miner-ui
cargo run -p bbc-pool-miner-ui -- --no-browser
```

On Windows the same command is `cargo build --release -p bbc-pool-miner-ui`. Settings live in `%APPDATA%\bbc-pool-miner` (or `%USERPROFILE%\AppData\Roaming\bbc-pool-miner`). The UI lists detected OpenCL GPUs by device index and starts the miner with `--backend opencl --device <idx>`. It defaults to `pool.blazarforce.net:3333` for GPU mining and `pool.blazarforce.net:3334` for CPU / agent mining, validates `bbc1…` payout addresses, and shows live hashrate, share counts, vardiff, job height, GPU/CPU usage, and a log console. GPU usage, CPU usage, and the last CLI `--gpu-usage` / `--cpu-usage` values persist in that folder. On a first launch with no `settings.json`, an OpenCL GPU selects the `opencl` backend on device 0 and port 3333; otherwise the backend is CPU on port 3334. The worker name defaults to the machine hostname, or `rig1`. The first GPU job builds the epoch DAG (about 3 GB of GPU memory).

## Dashboard

`bbc-pool-server` serves a single-page dashboard at `/` with pool hashrate, active workers, height, 0% pool fee, payout threshold, recent blocks, and a miner lookup box. The hero lists **GPU / High Hashrate (Port 3333)** and **CPU / AI Agents (Port 3334)** with copy-paste `bbc-pool-miner` commands. JSON remains bounded: `/stats` and `/api/stats` cap the miners array, `/api/ports` is the machine-readable port list, `/llms.txt` is a plain-text discovery document for agents, and `/api/miner/<address>` returns one miner with at most 20 recent payouts.

### Deploy both Stratum ports

```sh
cp pool.toml.example pool.toml
# set payout_address, keep:
#   stratum_bind = "0.0.0.0:3333"
#   cpu_stratum_bind = "0.0.0.0:3334"
#   start_difficulty = 65536
#   cpu_start_difficulty = 1024
cargo run -p bbc-pool-server -- --config pool.toml
```

Open firewall / security-group TCP 3333 and 3334 (and the stats port if the dashboard is public). To keep a GPU-only deployment, set `cpu_stratum_bind = ""`. Existing `pool.toml` files that omit the new keys pick up the 3334 defaults on upgrade. If TLS is enabled, both ports use the same certificate.

## Tests

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/build-contract.sh
```
