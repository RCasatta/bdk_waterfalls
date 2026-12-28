//! Scan a signet wallet, then sync it: `signet <descriptor> <change descriptor>`.
//!
//! `WATERFALLS_URL` overrides the default server.

use std::time::Instant;

use bdk_wallet::{bitcoin::Network, Wallet};
use bdk_waterfalls::{waterfalls_client::Builder, BdkWaterfallsClient};

const URL: &str = "https://waterfalls.liquidwebwallet.org/bitcoinsignet/api";

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut args = std::env::args().skip(1);
    let (Some(external), Some(internal)) = (args.next(), args.next()) else {
        anyhow::bail!("usage: signet <descriptor> <change descriptor>");
    };
    let url = std::env::var("WATERFALLS_URL").unwrap_or_else(|_| URL.to_string());
    let client = BdkWaterfallsClient::new(Builder::new(&url).build_blocking(), Network::Signet);

    let mut wallet = Wallet::create(external, internal)
        .network(Network::Signet)
        .create_wallet_no_persist()?;

    let start = Instant::now();
    let update = client.full_scan(wallet.start_full_scan(), 20, 5, true)?;
    wallet.apply_update(update)?;
    let elapsed = start.elapsed();
    log::info!("full scan: {elapsed:?}");

    let start = Instant::now();
    let update = client.sync(wallet.start_sync_with_revealed_spks(), 5, true)?;
    wallet.apply_update(update)?;
    let elapsed = start.elapsed();
    log::info!("sync: {elapsed:?}");

    let tip = wallet.latest_checkpoint().height();
    let txs = wallet.transactions().count();
    let balance = wallet.balance();
    log::info!("tip: {tip}, txs: {txs}, balance: {balance}");
    Ok(())
}
