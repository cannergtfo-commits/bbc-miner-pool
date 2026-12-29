# Pool #2 runbook

This is a second, independent pool instance. It uses its own payout wallet, payout
contract, database, ports, branding, and fee. Pool #1 keeps its current defaults
(0% fee, ports 3333/3334, `pool.blazarforce.net`).

Placeholders only. Do not commit keystores, passwords, or real payout addresses.
Do not deploy or broadcast until the owner has reviewed the simulation output.

## What you need

- A synced mainnet `bbc-node` on the pool host, RPC on loopback (`http://127.0.0.1:8645/rpc`).
- `bbc-pool-server` and `bbc-pool-cli` built from this repo.
- DNS and TLS for the placeholder host `pool2.blazarforce.net` (or the name you choose).

## 1. Create a new payout keystore on the target host

Never copy pool #1's key. Never put a password on argv or in git.

```sh
sudo install -d -m 0700 -o bbc-pool2 -g bbc-pool2 /var/lib/bbc-pool2 /etc/bbc-pool2
umask 077
# Write a long unique password into a 0600 file. Do not echo it into logs.
python3 - <<'PY'
import os, pathlib
p = pathlib.Path("/var/lib/bbc-pool2/payout.pw")
p.write_bytes(os.urandom(24).hex().encode() + b"\n")
p.chmod(0o600)
PY

bbc-pool-cli keystore-create \
  --out /var/lib/bbc-pool2/payout.keystore \
  --password-file /var/lib/bbc-pool2/payout.pw
```

The command prints only the new `bbc1…` address. Put that address in
`payout_address` and `fee_address`. Back up the keystore and the password file
separately.

## 2. Fund the payout wallet

Send enough BBC to the new address to cover the contract deploy and later payout
gas. Coinbase rewards from blocks this pool finds also land on `payout_address`.
Wait for 120 confirmations before treating the funding transfer as final.

## 3. Build and pin the payout contract

```sh
scripts/build-contract.sh
```

Record `sha256` and `bbc_code_hash`. They must match the values printed by a clean
rebuild of the same revision.

## 4. Dry-run, then deploy (owner approval required)

```sh
# dry-run: simulate only, does not broadcast
bbc-pool-cli --rpc http://127.0.0.1:8645/rpc \
  --keystore /var/lib/bbc-pool2/payout.keystore \
  --password-file /var/lib/bbc-pool2/payout.pw \
  deploy --wasm contracts/pool-payout/fixtures/pool_payout.wasm \
  --salt REPLACE_WITH_64_HEX_SALT
```

Check `simulate ok`, `gas_used`, `storage_deposit_needed`, and that
`contract_address` is a fresh `bbc1…` (not pool #1's contract). After the owner
approves:

```sh
bbc-pool-cli --rpc http://127.0.0.1:8645/rpc \
  --keystore /var/lib/bbc-pool2/payout.keystore \
  --password-file /var/lib/bbc-pool2/payout.pw \
  --broadcast deploy --wasm contracts/pool-payout/fixtures/pool_payout.wasm \
  --salt REPLACE_WITH_64_HEX_SALT
```

Wait until `bbc_getTransaction` reports at least 120 confirmations. Then
`bbc_getAccount` on the contract address must return the pinned code hash.

This repository does not deploy the contract for you.

## 5. Point the instance at the node and start it

```sh
sudo cp deploy/pool2/pool2.toml.example /etc/bbc-pool2/pool2.toml
# edit placeholders: payout_address, payout_contract, fee_address
sudo cp deploy/pool2/bbc-pool2.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now bbc-pool2.service
```

Confirm:

```sh
curl -s http://127.0.0.1:8081/health
curl -s http://127.0.0.1:8081/stats
```

`pool_fee_bps` must be `10` and `pool_fee_percent` must be `0.1`. `stratum` must
advertise `pool2.blazarforce.net:3335`.

## 6. Public HTTPS

Install the Caddy block from `deploy/pool2/Caddyfile.example`. Open TCP 3335 and
3336. Do not expose 8081 or the node RPC.

## Pool fee (0.1%)

`pool_fee_bps` is per instance. Default `0` leaves pool #1 unchanged.

On each found block:

1. `fee = floor(reward × pool_fee_bps / 10_000)` in base units.
2. The remainder is split by PPLNS.
3. Miner credits plus the fee always equal the reward.
4. Floor rounding never takes more than the configured rate.

If `fee_address` equals `payout_address` (the pool #2 example), the fee stays on
the payout wallet and is not paid out again as a miner credit. That balance covers
`distribute` gas. If `fee_address` is a different account, the fee is credited and
paid like any other recipient.

## Miner connect strings

```sh
bbc-pool-miner --pool pool2.blazarforce.net:3335 --address bbc1… --backend opencl --device 0 --gpu-usage 50
bbc-pool-miner --pool pool2.blazarforce.net:3336 --address bbc1… --backend cpu --cpu-usage 25
```

Optional worker namespace: `--worker` stays a short name; authorize also accepts
`pool2.bbc1….worker`.

## Owner decisions before pool #2 can go live

- Final public hostname, TLS certificates, and firewall ports.
- Whether pool #2 shares the existing node's RPC or gets its own node.
- Confirm `dry_run_payouts = false` only after a successful dry-run payout.
- Confirm the 0.1% fee and that `fee_address` is the new payout wallet.
- Independent review of the new keystore backup procedure.
