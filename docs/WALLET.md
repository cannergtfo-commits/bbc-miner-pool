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

## Node for sending

The graphical miner's Wallet panel and the `send`, `receive`, and `address`
commands use the public HTTPS node `https://rpc.blazarforce.net/rpc` by default.
The wallet signs transactions on your computer and sends only signed transactions
to the node. Every send is simulated first and broadcast only if the simulation
succeeds. The graphical Wallet panel reads balances and activity from the public
explorer.

To use a local node, open **Node for sending** in the Wallet panel and save
`http://127.0.0.1:8645/rpc`, or save another `https://` node URL. Clear the field
and save to restore the public default. The choice is remembered.
On the command line:

```sh
bbc-pool-miner send --to bbc1EXTENSION_ADDRESS --amount 1.5 --rpc http://127.0.0.1:8645/rpc
bbc-pool-miner receive --rpc https://node.example.com/rpc
```

Plain HTTP is allowed only for a node on the same computer. Wallet network calls
are spaced at least 150 ms apart. If the public node rate-limits requests
(HTTP 429), the wallet stops and tells you how long to wait; it does not
automatically retry a send.
