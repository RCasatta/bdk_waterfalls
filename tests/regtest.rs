//! Tests against a waterfalls server with a regtest node (`BITCOIND_EXEC`).

use std::collections::BTreeSet;

use bdk_wallet::bitcoin::{Address, Amount, Network, OutPoint, Txid};
use bdk_wallet::chain::{spk_client::SyncRequest, ChainPosition};
use bdk_wallet::{KeychainKind, Wallet};
use bdk_waterfalls::{waterfalls_client::Builder, BdkWaterfallsClient, Error};
use bitcoind::bitcoincore_rpc::RpcApi;
use tokio::runtime::Runtime;
use waterfalls::{be, test_env, test_env::TestEnv};

const EXTERNAL: &str = "tr(tpubDDh1wUM29wsoJnHomNYrEwhGainWHUSzErfNrsZKiCjQWWUjFLwhtAqWvGUKc4oESXqcGKdbPDv7fBDsPHPYitNuGNrJ9BKrW1GPxUyiUUb/0/*)";
const INTERNAL: &str = "tr(tpubDDh1wUM29wsoJnHomNYrEwhGainWHUSzErfNrsZKiCjQWWUjFLwhtAqWvGUKc4oESXqcGKdbPDv7fBDsPHPYitNuGNrJ9BKrW1GPxUyiUUb/1/*)";

struct Env {
    rt: Runtime,
    env: TestEnv,
    client: BdkWaterfallsClient,
}

impl Env {
    fn new() -> Self {
        Self::with_max_txs_seen(25)
    }

    fn with_max_txs_seen(max_txs_seen: usize) -> Self {
        let _ = env_logger::try_init();
        let exe = std::env::var("BITCOIND_EXEC").expect("BITCOIND_EXEC must be set");
        let rt = Runtime::new().unwrap();
        let env = rt.block_on(test_env::launch_with_max_txs_seen(
            exe,
            be::Family::Bitcoin,
            max_txs_seen,
        ));
        let client = Self::client(&env);
        Self { rt, env, client }
    }

    fn client(env: &TestEnv) -> BdkWaterfallsClient {
        let client = Builder::new(env.base_url()).build_blocking();
        BdkWaterfallsClient::new(client, Network::Regtest)
    }

    fn send(&self, address: &Address, sats: u64) -> Txid {
        self.env
            .send_to(&be::Address::Bitcoin(address.clone()), sats)
            .bitcoin()
    }

    fn mine(&self, blocks: u32) {
        self.rt.block_on(self.env.node_generate(blocks));
    }

    /// Wait for the server to see (or not) a transaction in the history of an address.
    fn wait_seen(&self, txid: Txid, seen: bool) {
        for _ in 0..100 {
            let request = SyncRequest::<()>::builder().txids([txid]);
            let update = self.client.sync(request, 1, false).unwrap().tx_update;
            if update.txs.is_empty() != seen {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{txid} seen is not {seen}");
    }

    fn full_scan(&self, wallet: &mut Wallet) {
        let update = self
            .client
            .full_scan(wallet.start_full_scan(), 20, 4, true)
            .unwrap();
        wallet.apply_update(update).unwrap();
    }

    fn sync(&self, wallet: &mut Wallet) {
        let update = self
            .client
            .sync(wallet.start_sync_with_revealed_spks(), 4, true)
            .unwrap();
        wallet.apply_update(update).unwrap();
    }

    fn shutdown(self) {
        self.rt.block_on(self.env.shutdown());
    }
}

fn wallet() -> Wallet {
    Wallet::create(EXTERNAL, INTERNAL)
        .network(Network::Regtest)
        .create_wallet_no_persist()
        .unwrap()
}

fn is_confirmed(wallet: &Wallet, txid: Txid) -> bool {
    matches!(
        wallet.get_tx(txid).unwrap().chain_position,
        ChainPosition::Confirmed { .. }
    )
}

#[test]
fn full_scan_and_sync() {
    let env = Env::new();
    let mut wallet = wallet();
    let address = |wallet: &Wallet, k, i| wallet.peek_address(k, i).address;

    // the second one is found only by going on after the first batch, of 50 per keychain
    let first = env.send(&address(&wallet, KeychainKind::External, 45), 10_000);
    let second = env.send(&address(&wallet, KeychainKind::External, 60), 20_000);
    let change = env.send(&address(&wallet, KeychainKind::Internal, 3), 30_000);
    env.mine(1);
    let unconfirmed = env.send(&address(&wallet, KeychainKind::External, 0), 40_000);
    env.wait_seen(unconfirmed, true);

    env.full_scan(&mut wallet);
    assert_eq!(wallet.balance().total(), Amount::from_sat(100_000));
    assert_eq!(wallet.derivation_index(KeychainKind::External), Some(60));
    assert_eq!(wallet.derivation_index(KeychainKind::Internal), Some(3));
    for txid in [first, second, change] {
        assert!(is_confirmed(&wallet, txid));
    }
    assert!(!is_confirmed(&wallet, unconfirmed));
    let tip = env.client.inner.get_tip_hash().unwrap();
    assert_eq!(wallet.latest_checkpoint().hash(), tip);
    // the inputs are not of the wallet: it fails without the previous outputs
    for txid in [first, unconfirmed] {
        let tx = wallet.get_tx(txid).unwrap().tx_node.tx;
        assert!(wallet.calculate_fee(&tx).unwrap() > Amount::ZERO);
    }

    env.mine(1);
    env.sync(&mut wallet);
    assert!(is_confirmed(&wallet, unconfirmed));

    assert_eq!(
        env.client.get_tip().unwrap().h,
        wallet.latest_checkpoint().height()
    );

    // nothing to look up, the chain is updated anyway
    env.mine(1);
    let request = SyncRequest::<()>::builder().chain_tip(wallet.latest_checkpoint());
    let update = env.client.sync(request, 4, true).unwrap();
    wallet.apply_update(update).unwrap();
    let tip = env.client.inner.get_tip_hash().unwrap();
    assert_eq!(wallet.latest_checkpoint().hash(), tip);

    env.shutdown();
}

#[test]
fn bdk_wallet_4() {
    let env = Env::new();
    let mut wallet = bdk_wallet_4::Wallet::create(EXTERNAL, INTERNAL)
        .network(Network::Regtest)
        .create_wallet_no_persist()
        .unwrap();
    let address = wallet
        .reveal_next_address(bdk_wallet_4::KeychainKind::External)
        .address;
    env.send(&address, 10_000);
    env.mine(1);
    let update = env
        .client
        .full_scan(wallet.start_full_scan(), 20, 4, true)
        .unwrap();
    wallet.apply_update(update).unwrap();
    assert_eq!(wallet.balance().confirmed, Amount::from_sat(10_000));

    env.send(&address, 20_000);
    env.mine(1);
    let request = wallet.start_sync_with_revealed_spks();
    let update = env.client.sync(request, 4, true).unwrap();
    wallet.apply_update(update).unwrap();
    assert_eq!(wallet.balance().confirmed, Amount::from_sat(30_000));
    env.shutdown();
}

/// The server returns a part of the history of a reused address, the rest has to be asked for.
#[test]
fn truncated_history() {
    let env = Env::with_max_txs_seen(3);
    let mut wallet = wallet();
    let address = wallet.reveal_next_address(KeychainKind::External).address;
    for _ in 0..7 {
        env.send(&address, 10_000);
    }
    env.mine(1);
    let unconfirmed = env.send(&address, 10_000);
    env.wait_seen(unconfirmed, true);

    env.full_scan(&mut wallet);
    assert_eq!(wallet.transactions().count(), 8);
    // known transactions beyond the first page must not be considered evicted
    env.sync(&mut wallet);
    assert_eq!(wallet.transactions().count(), 8);
    assert_eq!(wallet.balance().total(), Amount::from_sat(80_000));
    env.shutdown();
}

#[test]
fn replaced_tx_is_evicted() {
    let env = Env::new();
    let mut wallet = wallet();
    let address = wallet.reveal_next_address(KeychainKind::External).address;
    let replaced = env.send(&address, 10_000);
    env.wait_seen(replaced, true);
    env.sync(&mut wallet);
    assert!(wallet.get_tx(replaced).is_some());

    let bump: serde_json::Value = env
        .env
        .node()
        .client
        .call("bumpfee", &[replaced.to_string().into()])
        .unwrap();
    let replacement: Txid = bump["txid"].as_str().unwrap().parse().unwrap();
    env.wait_seen(replacement, true);
    env.wait_seen(replaced, false);

    env.sync(&mut wallet);
    assert!(wallet.get_tx(replaced).is_none());
    assert!(wallet.get_tx(replacement).is_some());
    assert_eq!(wallet.balance().total(), Amount::from_sat(10_000));
    env.shutdown();
}

/// Nothing the wallet receives conflicts with the cancelled transaction.
#[test]
fn cancelled_tx_is_evicted() {
    let env = Env::new();
    let node = &env.env.node().client;
    let mut wallet = wallet();
    let address = wallet.reveal_next_address(KeychainKind::External).address;
    let cancelled = env.send(&address, 10_000);
    env.wait_seen(cancelled, true);
    env.sync(&mut wallet);
    assert_eq!(wallet.balance().total(), Amount::from_sat(10_000));

    // spend the same input to an address of the node
    let input = env.client.fetch_tx(cancelled).unwrap().unwrap().input[0].previous_output;
    let previous = env.client.fetch_tx(input.txid).unwrap().unwrap();
    let value = previous.output[input.vout as usize].value - Amount::from_sat(100_000);
    let to: String = node.call("getnewaddress", &[]).unwrap();
    let raw: String = node
        .call(
            "createrawtransaction",
            &[
                serde_json::json!([{"txid": input.txid, "vout": input.vout}]),
                serde_json::json!({ to: value.to_btc() }),
            ],
        )
        .unwrap();
    let signed: serde_json::Value = node
        .call("signrawtransactionwithwallet", &[raw.into()])
        .unwrap();
    let replacement: Txid = node
        .call("sendrawtransaction", &[signed["hex"].clone()])
        .unwrap();
    env.wait_seen(replacement, true);
    env.wait_seen(cancelled, false);

    env.sync(&mut wallet);
    assert!(wallet.get_tx(cancelled).is_none());
    assert_eq!(wallet.balance().total(), Amount::ZERO);
    env.shutdown();
}

#[test]
fn reorg() {
    let env = Env::new();
    let mut wallet = wallet();
    let address = wallet.reveal_next_address(KeychainKind::External).address;
    let txid = env.send(&address, 10_000);
    env.mine(2);
    env.sync(&mut wallet);
    let old = wallet.latest_checkpoint();
    let ChainPosition::Confirmed { anchor, .. } = wallet.get_tx(txid).unwrap().chain_position
    else {
        panic!("not confirmed");
    };

    env.env
        .invalidate_block(anchor.block_id.hash.to_string().parse().unwrap());
    env.mine(4);
    env.sync(&mut wallet);
    let new = wallet.latest_checkpoint();
    assert_eq!(new.height(), old.height() + 2);
    assert_ne!(new.get(old.height()).map(|c| c.hash()), Some(old.hash()));
    let ChainPosition::Confirmed { anchor: moved, .. } =
        wallet.get_tx(txid).unwrap().chain_position
    else {
        panic!("not confirmed");
    };
    assert_ne!(moved.block_id.hash, anchor.block_id.hash);
    env.shutdown();
}

#[test]
fn txids_and_outpoints() {
    let env = Env::new();
    let unknown = "0000000000000000000000000000000000000000000000000000000000000001"
        .parse()
        .unwrap();
    assert!(env.client.fetch_tx(unknown).unwrap().is_none());
    assert!(env.client.get_tx_status(unknown).unwrap().is_none());

    let be::Address::Bitcoin(address) = env.env.get_new_address(None) else {
        unreachable!()
    };
    let txid = env.send(&address, 10_000);
    // known before it's in the history of the address
    assert!(!env.client.get_tx_status(txid).unwrap().unwrap().confirmed);
    env.wait_seen(txid, true);
    // the node accepts again a transaction it has in the mempool
    let tx = env.client.fetch_tx(txid).unwrap().unwrap();
    env.client.broadcast(&tx).unwrap();
    env.mine(1);
    let status = env.client.get_tx_status(txid).unwrap().unwrap();
    assert!(status.confirmed && status.block_time.is_some());

    // the inputs of the transaction are outputs it spends
    let tx = env.client.fetch_tx(txid).unwrap().unwrap();
    let spent = tx.input[0].previous_output;
    let (spending, status) = env.client.get_spending_tx(spent).unwrap().unwrap();
    assert_eq!(spending, txid);
    assert!(status.confirmed);
    let vout = tx
        .output
        .iter()
        .position(|o| o.script_pubkey == address.script_pubkey())
        .unwrap();
    let unspent = OutPoint::new(txid, vout as u32);
    assert!(env.client.get_spending_tx(unspent).unwrap().is_none());

    let request = SyncRequest::<()>::builder().txids([txid, unknown]);
    let update = env.client.sync(request, 4, false).unwrap().tx_update;
    assert_eq!(update.txs.len(), 1);
    assert_eq!(update.anchors.len(), 1);

    let request = SyncRequest::<()>::builder().outpoints([spent]);
    let update = env.client.sync(request, 4, false).unwrap().tx_update;
    let got: BTreeSet<_> = update.txs.iter().map(|tx| tx.compute_txid()).collect();
    assert_eq!(got, [spent.txid, txid].into());
    env.shutdown();
}

#[test]
fn wrong_network() {
    let env = Env::new();
    let wallet = Wallet::create(EXTERNAL, INTERNAL)
        .network(Network::Signet)
        .create_wallet_no_persist()
        .unwrap();
    let result = env.client.full_scan(wallet.start_full_scan(), 20, 4, true);
    let genesis = wallet.latest_checkpoint().hash();
    assert!(matches!(result, Err(Error::NoPointOfAgreement(hash)) if hash == genesis));
    env.shutdown();
}
