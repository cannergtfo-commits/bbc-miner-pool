# Pool miner wallet

Mining still works with only a payout address. The wallet is optional.

Keys stay in an encrypted `BBCKEYS1` keystore under the miner data directory
(`wallets/<bbc1…>.keystore`). The password is read with no echo, or from
`--password-stdin`. Keys, seeds, and passwords are never printed.

## Create

```sh
bbc-pool-miner wallet create
```

## Receive

Copy the address into the Blazar Wallet browser extension, or show it here:

```sh
bbc-pool-miner receive
bbc-pool-miner address
```

## Send mined BBC to the Blazar Wallet extension

1. In the extension, copy your `bbc1…` receive address.
2. Send from the miner wallet:

```sh
bbc-pool-miner send --to bbc1EXTENSION_ADDRESS --amount 1.5
```

The miner checks the address and mainnet chain id, simulates the transfer, shows
the fee, and asks for confirmation. Scripts can pass `--yes`. After broadcast it
prints the txid and `https://explorer.blazarforce.net/#/tx/<txid>` and tracks
confirmations up to 120.

Use `--from bbc1…` when more than one keystore is present.
