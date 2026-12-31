# bdk_waterfalls

Update a [BDK](https://bitcoindevkit.org) wallet from a
[waterfalls](https://github.com/RCasatta/waterfalls) server.

Electrum and Esplora clients ask for the history of each script on its own. Waterfalls returns the
histories of many addresses, with the block of each transaction and the chain tip, in a single
response. A sync takes one request for every 100 scripts, plus one for each transaction that isn't in
the cache yet.

```rust,no_run
use bdk_waterfalls::{waterfalls_client, BdkWaterfallsClient};
use bdk_wallet::bitcoin::Network;

# fn sync(wallet: &mut bdk_wallet::Wallet) -> anyhow::Result<()> {
let url = "https://waterfalls.liquidwebwallet.org/bitcoinsignet/api";
let client = waterfalls_client::Builder::new(url).build_blocking();
let client = BdkWaterfallsClient::new(client, Network::Signet);
client.populate_tx_cache(wallet.tx_graph().full_txs().map(|tx_node| tx_node.tx));

// first time: stop gap 20, 5 parallel requests, get also the spent outputs
let update = client.full_scan(wallet.start_full_scan(), 20, 5, true)?;
wallet.apply_update(update)?;

// then
let update = client.sync(wallet.start_sync_with_revealed_spks(), 5, true)?;
wallet.apply_update(update)?;
# Ok(())
# }
```

It depends on `bdk_core` only, and it's tested with `bdk_wallet` 3.2 and 4.0.0-alpha.

## Things to know

- Scripts are sent as addresses, not as a descriptor, which BDK requests don't have. The server learns
  the addresses it's asked for, including the unused ones up to the stop gap, but can't derive others
  as it could with a descriptor. Scripts without an address (P2PK,
  bare multisig) fail with `Error::NonAddressScript`.
- `Error::ChainChanged` means the chain changed during the scan, usually for a reorg: build a new
  request and try again.
- The server must be `waterfalls` 0.12 or later, the first with the status of a transaction.
  From 0.13 `BdkWaterfallsClient::get_tx_and_status` takes a single request for old transactions.
- The server is trusted: the updates are not checked against proofs that the transactions are in the
  blocks it says. To verify one, get its proof with `client.inner.get_merkle_proof`.
- Responses can be cached for a few seconds (5 by default), so a sync right after a broadcast may not
  include the transaction yet. For 30 seconds a transaction sent with
  `BdkWaterfallsClient::broadcast` isn't reported as evicted for this, nor the ones it replaces as
  seen, by the same client. If you broadcast in another way, wait before syncing. When recording a
  replacement with `Wallet::apply_unconfirmed_txs`, use a later time than the ones of the original
  and of the transactions spending it.
- Only the blocking client is supported.

## Development

`nix develop` (or direnv) provides the toolchain and the `bitcoind` used by the tests.

```bash
cargo test
cargo test -- --ignored                    # uses the public signet server
cargo run --example signet -- <descriptor> <change descriptor>
```
