//! Test against the public signet server.

use bdk_wallet::{bitcoin::Network, KeychainKind, Wallet};
use bdk_waterfalls::{waterfalls_client::Builder, BdkWaterfallsClient};

const URL: &str = "https://waterfalls.liquidwebwallet.org/bitcoinsignet/api";
const EXTERNAL: &str = "tr(tpubDDh1wUM29wsoJnHomNYrEwhGainWHUSzErfNrsZKiCjQWWUjFLwhtAqWvGUKc4oESXqcGKdbPDv7fBDsPHPYitNuGNrJ9BKrW1GPxUyiUUb/0/*)";
const INTERNAL: &str = "tr(tpubDDh1wUM29wsoJnHomNYrEwhGainWHUSzErfNrsZKiCjQWWUjFLwhtAqWvGUKc4oESXqcGKdbPDv7fBDsPHPYitNuGNrJ9BKrW1GPxUyiUUb/1/*)";

/// Scanning by address must find what the server finds scanning by descriptor.
#[test]
#[ignore = "requires internet"]
fn same_txs_as_descriptor_scan() {
    let client = BdkWaterfallsClient::new(Builder::new(URL).build_blocking(), Network::Signet);
    let mut wallet = Wallet::create(EXTERNAL, INTERNAL)
        .network(Network::Signet)
        .create_wallet_no_persist()
        .unwrap();
    let update = client
        .full_scan(wallet.start_full_scan(), 20, 5, true)
        .unwrap();
    wallet.apply_update(update).unwrap();
    assert!(!client.get_fee_estimates().unwrap().is_empty());

    for (keychain, descriptor) in [
        (KeychainKind::External, EXTERNAL),
        (KeychainKind::Internal, INTERNAL),
    ] {
        let response = client.inner.waterfalls(descriptor).unwrap();
        let histories = response.txs_seen.values().next().unwrap();
        let last_active = histories.iter().rposition(|h| !h.is_empty()).unwrap();
        assert_eq!(wallet.derivation_index(keychain), Some(last_active as u32));
        for tx_seen in histories.iter().flatten() {
            assert!(wallet.get_tx(tx_seen.txid).is_some());
        }
    }
}
