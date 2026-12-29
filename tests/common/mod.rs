//! The environment of the tests: a waterfalls server with a regtest node (`BITCOIND_EXEC`).
#![allow(dead_code)] // every test file uses a part of it

use bdk_wallet::bitcoin::{Address, Network, Txid};
use bdk_wallet::chain::spk_client::SyncRequest;
use bdk_wallet::Wallet;
use bdk_waterfalls::{waterfalls_client::Builder, BdkWaterfallsClient};
use tokio::runtime::Runtime;
use waterfalls::{be, test_env, test_env::TestEnv};

pub struct Env {
    pub rt: Runtime,
    pub env: TestEnv,
    pub client: BdkWaterfallsClient,
}

impl Env {
    pub fn new() -> Self {
        Self::with_max_txs_seen(25)
    }

    pub fn with_max_txs_seen(max_txs_seen: usize) -> Self {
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

    pub fn client(env: &TestEnv) -> BdkWaterfallsClient {
        let client = Builder::new(env.base_url()).build_blocking();
        BdkWaterfallsClient::new(client, Network::Regtest)
    }

    pub fn send(&self, address: &Address, sats: u64) -> Txid {
        self.env
            .send_to(&be::Address::Bitcoin(address.clone()), sats)
            .bitcoin()
    }

    pub fn mine(&self, blocks: u32) {
        self.rt.block_on(self.env.node_generate(blocks));
    }

    /// Wait for the server to see (or not) a transaction in the history of an address.
    pub fn wait_seen(&self, txid: Txid, seen: bool) {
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

    pub fn full_scan(&self, wallet: &mut Wallet) {
        let update = self
            .client
            .full_scan(wallet.start_full_scan(), 20, 4, true)
            .unwrap();
        wallet.apply_update(update).unwrap();
    }

    pub fn sync(&self, wallet: &mut Wallet) {
        let update = self
            .client
            .sync(wallet.start_sync_with_revealed_spks(), 4, true)
            .unwrap();
        wallet.apply_update(update).unwrap();
    }

    pub fn shutdown(self) {
        self.rt.block_on(self.env.shutdown());
    }
}
