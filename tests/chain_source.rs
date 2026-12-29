//! The tests of the other chain sources of BDK, ported from `bdk_electrum` (`test_electrum.rs`, most
//! of them are also in `bdk_esplora`). The ones not needing a node are in `mock.rs`.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use bdk_wallet::bitcoin::{
    hashes::Hash, Address, Amount, BlockHash, Network, OutPoint, ScriptBuf, Transaction, Txid,
    WScriptHash,
};
use bdk_wallet::chain::{
    local_chain::LocalChain,
    spk_client::{FullScanRequest, SyncRequest},
    spk_txout::SpkTxOutIndex,
    Balance, ConfirmationBlockTime, IndexedTxGraph, TxGraph, TxUpdate,
};
use bdk_waterfalls::BdkWaterfallsClient;
use bitcoind::bitcoincore_rpc::{
    json::{CreateRawTransactionInput, ListUnspentResultEntry},
    Client, RpcApi,
};
use common::Env;

const SEND_AMOUNT: Amount = Amount::from_sat(10_000);

/// What receives the updates, tracking a script.
struct Receiver {
    spk: ScriptBuf,
    chain: LocalChain,
    graph: IndexedTxGraph<ConfirmationBlockTime, SpkTxOutIndex<()>>,
}

impl Receiver {
    fn new(env: &Env, spk: ScriptBuf) -> Self {
        let mut index = SpkTxOutIndex::default();
        index.insert_spk((), spk.clone());
        let genesis = node(env).get_block_hash(0).unwrap();
        Self {
            spk,
            chain: LocalChain::from_genesis_hash(genesis).0,
            graph: IndexedTxGraph::new(index),
        }
    }

    /// Of a script not of the node.
    fn untracked_by_node(env: &Env) -> Self {
        Self::new(env, ScriptBuf::new_p2wsh(&WScriptHash::all_zeros()))
    }

    fn address(&self) -> Address {
        Address::from_script(&self.spk, Network::Regtest).unwrap()
    }

    fn sync(&mut self, env: &Env) -> TxUpdate<ConfirmationBlockTime> {
        let tip = self.chain.tip();
        let expected: Vec<_> = self
            .graph
            .list_expected_spk_txids(&self.chain, tip.block_id(), ..)
            .collect();
        let request = SyncRequest::builder()
            .chain_tip(tip)
            .spks([self.spk.clone()])
            .expected_spk_txids(expected);
        let response = env.client.sync(request, 5, true).unwrap();
        self.chain
            .apply_update(response.chain_update.unwrap())
            .unwrap();
        let _ = self.graph.apply_update(response.tx_update.clone());
        response.tx_update
    }

    #[track_caller]
    fn assert_balance(&self, confirmed: Amount, untrusted_pending: Amount) {
        let balance = self.graph.graph().balance(
            &self.chain,
            self.chain.tip().block_id(),
            Default::default(),
            self.graph.index.outpoints().iter().cloned(),
            |_, _| false,
        );
        let expected = Balance {
            confirmed,
            untrusted_pending,
            ..Default::default()
        };
        assert_eq!(balance, expected);
    }
}

fn node(env: &Env) -> &Client {
    &env.env.node().client
}

fn txids<'a>(txs: impl IntoIterator<Item = &'a std::sync::Arc<Transaction>>) -> BTreeSet<Txid> {
    txs.into_iter().map(|tx| tx.compute_txid()).collect()
}

fn wait_tip(env: &Env, hash: BlockHash) {
    let hash = hash.to_string().parse().unwrap();
    env.rt
        .block_on(env.env.client().wait_tip_hash(hash))
        .unwrap();
}

/// Replace the last `depth` blocks with as many, without transactions if `empty`.
fn replace_blocks(env: &Env, depth: u64, empty: bool) {
    let node = node(env);
    let height = node.get_block_count().unwrap();
    let first = node.get_block_hash(height + 1 - depth).unwrap();
    node.invalidate_block(&first).unwrap();
    let address = node.get_new_address(None, None).unwrap().assume_checked();
    for _ in 0..depth {
        if empty {
            let args = [address.to_string().into(), serde_json::json!([])];
            node.call::<serde_json::Value>("generateblock", &args)
                .unwrap();
        } else {
            node.generate_to_address(1, &address).unwrap();
        }
    }
    assert_eq!(node.get_block_count().unwrap(), height);
    wait_tip(env, node.get_best_block_hash().unwrap());
}

/// Spend an output of the node to `to`, without broadcasting the transaction.
fn spend(env: &Env, utxo: &ListUnspentResultEntry, to: &Address, fee: u64) -> Transaction {
    let input = CreateRawTransactionInput {
        txid: utxo.txid,
        vout: utxo.vout,
        sequence: None,
    };
    let outputs = [(to.to_string(), utxo.amount - Amount::from_sat(fee))];
    let tx = node(env)
        .create_raw_transaction(&[input], &outputs.into(), None, None)
        .unwrap();
    let signed = node(env)
        .sign_raw_transaction_with_wallet(&tx, None, None)
        .unwrap();
    signed.transaction().unwrap()
}

/// The fees calculated from the update are the ones the node knows.
fn assert_fees(env: &Env, graph: &TxGraph<ConfirmationBlockTime>) {
    for tx in graph.full_txs() {
        // not `get_transaction`: its type requires a field that recent nodes don't return
        let info: serde_json::Value = node(env)
            .call("gettransaction", &[tx.txid.to_string().into()])
            .unwrap();
        let fee = Amount::from_btc(info["fee"].as_f64().unwrap().abs()).unwrap();
        assert_eq!(graph.calculate_fee(&tx.tx).unwrap(), fee);
    }
}

#[test]
fn detect_receive_tx_cancel() {
    let env = Env::new();
    let mut receiver = Receiver::untracked_by_node(&env);
    let utxo = node(&env).list_unspent(None, None, None, None, None);
    let utxo = utxo.unwrap().remove(0);
    let sender = Address::from_script(&utxo.script_pub_key, Network::Regtest).unwrap();
    let send = spend(&env, &utxo, &receiver.address(), 1_000);
    let undo = spend(&env, &utxo, &sender, 2_000);

    let send_txid = node(&env).send_raw_transaction(&send).unwrap();
    env.wait_seen(send_txid, true);
    let update = receiver.sync(&env);
    assert!(txids(&update.txs).contains(&send_txid));

    let undo_txid = node(&env).send_raw_transaction(&undo).unwrap();
    env.wait_seen(undo_txid, true);
    let update = receiver.sync(&env);
    assert!(update
        .evicted_ats
        .iter()
        .any(|(txid, _)| *txid == send_txid));
    receiver.assert_balance(Amount::ZERO, Amount::ZERO);
    env.shutdown();
}

/// A transaction spending another unconfirmed one.
#[test]
fn chained_mempool_tx_sync() {
    let env = Env::new();
    let address = node(&env).get_new_address(None, None).unwrap();
    let address = address.assume_checked();
    let first = env.send(&address, 100_000);
    let utxo = node(&env)
        .list_unspent(Some(0), None, Some(&[&address]), Some(true), None)
        .unwrap()
        .remove(0);
    assert_eq!(utxo.txid, first);
    let tx = spend(&env, &utxo, &address, 1_000);
    let second = node(&env).send_raw_transaction(&tx).unwrap();
    env.wait_seen(second, true);

    let request = SyncRequest::<()>::builder()
        .spks([address.script_pubkey()])
        .build();
    let time = request.start_time();
    let update = env.client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.seen_ats, [(first, time), (second, time)].into());
    env.shutdown();
}

#[test]
fn update_tx_graph_without_keychain() {
    let env = Env::new();
    let addresses = test_addresses();
    let sent = [
        env.send(&addresses[0], 10_000),
        env.send(&addresses[1], 20_000),
    ];
    env.mine(1);

    // all the blocks are known: the update must not add others
    let node = node(&env);
    let hashes: BTreeMap<u32, BlockHash> = (0..=node.get_block_count().unwrap())
        .map(|height| (height as u32, node.get_block_hash(height).unwrap()))
        .collect();
    let tip = LocalChain::from_blocks(hashes.clone()).unwrap().tip();
    let request = SyncRequest::<()>::builder()
        .chain_tip(tip)
        .spks(addresses[..2].iter().map(|a| a.script_pubkey()));
    let response = env.client.sync(request, 1, true).unwrap();
    for checkpoint in response.chain_update.unwrap().iter() {
        assert_eq!(hashes[&checkpoint.height()], checkpoint.hash());
    }

    assert_eq!(txids(&response.tx_update.txs), sent.into());
    let mut graph = TxGraph::default();
    let _ = graph.apply_update(response.tx_update);
    assert_fees(&env, &graph);
    env.shutdown();
}

/// Scan the addresses, and return the transactions found and the last active index.
fn scan(
    client: &BdkWaterfallsClient,
    stop_gap: usize,
    last_revealed: Option<u32>,
) -> (BTreeSet<Txid>, Option<u32>) {
    let spks = (0u32..).zip(test_addresses().into_iter().map(|a| a.script_pubkey()));
    let mut request = FullScanRequest::builder().spks_for_keychain(0, spks);
    if let Some(index) = last_revealed {
        request = request.last_revealed_for_keychain(0, index);
    }
    let response = client.full_scan(request, stop_gap, 1, false).unwrap();
    (
        txids(&response.tx_update.txs),
        response.last_active_indices.get(&0).copied(),
    )
}

#[test]
fn update_tx_graph_stop_gap() {
    let env = Env::new();
    // with larger batches more scripts than the stop gap are checked
    let client = Env::client(&env.env).with_batch_size(1);
    let addresses = test_addresses();

    let fourth = env.send(&addresses[3], 10_000);
    env.mine(1);
    assert_eq!(scan(&client, 3, None), ([].into(), None));
    assert_eq!(scan(&client, 4, None), ([fourth].into(), Some(3)));

    let last = env.send(&addresses[9], 10_000);
    env.mine(1);
    assert_eq!(scan(&client, 5, None), ([fourth].into(), Some(3)));
    assert_eq!(scan(&client, 6, None), ([fourth, last].into(), Some(9)));
    env.shutdown();
}

/// The revealed scripts are scanned before applying the stop gap, which is still applied after them.
#[test]
fn stop_gap_past_last_revealed() {
    let env = Env::new();
    let client = Env::client(&env.env).with_batch_size(1);
    let last = env.send(&test_addresses()[9], 10_000);
    env.mine(1);
    assert_eq!(scan(&client, 3, Some(9)), ([last].into(), Some(9)));
    assert_eq!(scan(&client, 3, Some(3)), ([].into(), None));
    env.shutdown();
}

#[test]
fn sync() {
    let env = Env::new();
    let mut receiver = Receiver::untracked_by_node(&env);
    let txid = env.send(&receiver.address(), SEND_AMOUNT.to_sat());
    env.wait_seen(txid, true);
    receiver.sync(&env);
    receiver.assert_balance(Amount::ZERO, SEND_AMOUNT);

    env.mine(1);
    receiver.sync(&env);
    receiver.assert_balance(SEND_AMOUNT, Amount::ZERO);

    // back to the mempool
    replace_blocks(&env, 1, true);
    env.wait_seen(txid, true);
    receiver.sync(&env);
    receiver.assert_balance(Amount::ZERO, SEND_AMOUNT);

    env.mine(1);
    receiver.sync(&env);
    receiver.assert_balance(SEND_AMOUNT, Amount::ZERO);
    assert_fees(&env, receiver.graph.graph());
    env.shutdown();
}

/// The anchor must be in the new block, whether or not the next sync is many blocks later.
#[test]
fn reorg_remined_at_same_height() {
    for blocks_after_reorg in [0, 20] {
        let env = Env::new();
        let mut receiver = Receiver::untracked_by_node(&env);
        let txid = env.send(&receiver.address(), SEND_AMOUNT.to_sat());
        env.mine(1);
        receiver.sync(&env);

        let height = node(&env).get_block_count().unwrap();
        replace_blocks(&env, 1, false);
        if blocks_after_reorg > 0 {
            env.mine(blocks_after_reorg);
        }
        receiver.sync(&env);
        let hash = node(&env).get_block_hash(height).unwrap();
        let anchors = &receiver.graph.graph().all_anchors()[&txid];
        assert!(anchors.iter().any(|a| a.block_id.hash == hash));
        receiver.assert_balance(SEND_AMOUNT, Amount::ZERO);
        env.shutdown();
    }
}

/// Reorgs of increasing depth, each making one more transaction unconfirmed.
#[test]
fn tx_can_become_unconfirmed_after_reorg() {
    const REORG_COUNT: u64 = 8;
    let env = Env::new();
    let mut receiver = Receiver::untracked_by_node(&env);
    let mut sent = vec![];
    for _ in 0..REORG_COUNT {
        let txid = env.send(&receiver.address(), SEND_AMOUNT.to_sat());
        env.mine(1);
        sent.push((node(&env).get_best_block_hash().unwrap(), txid));
    }
    let initial = receiver.sync(&env).anchors;
    let anchors: Vec<_> = initial.iter().map(|(a, t)| (a.block_id.hash, *t)).collect();
    assert_eq!(anchors, sent);
    receiver.assert_balance(SEND_AMOUNT * REORG_COUNT, Amount::ZERO);

    for depth in 1..=REORG_COUNT {
        replace_blocks(&env, depth, true);
        for (_, txid) in sent.iter().rev().take(depth as usize) {
            env.wait_seen(*txid, true);
        }
        let update = receiver.sync(&env);
        assert!(initial.is_superset(&update.anchors));
        receiver.assert_balance(SEND_AMOUNT * (REORG_COUNT - depth), SEND_AMOUNT * depth);
    }
    env.shutdown();
}

#[test]
fn sync_with_coinbase() {
    let env = Env::new();
    let mut receiver = Receiver::untracked_by_node(&env);
    let hashes = node(&env)
        .generate_to_address(101, &receiver.address())
        .unwrap();
    wait_tip(&env, hashes[100]);
    let update = receiver.sync(&env);
    assert_eq!(update.txs.len(), 101);
    assert!(update.seen_ats.is_empty());
    env.shutdown();
}

/// The output spent by a transaction received is in the update, to calculate its fee.
#[test]
fn check_fee_calculation() {
    let env = Env::new();
    let mut receiver = Receiver::untracked_by_node(&env);
    let txid = env.send(&receiver.address(), SEND_AMOUNT.to_sat());
    env.mine(1);
    receiver.sync(&env);
    receiver.assert_balance(SEND_AMOUNT, Amount::ZERO);

    let graph = receiver.graph.graph();
    for input in &graph.get_tx(txid).unwrap().input {
        let OutPoint { txid, vout } = input.previous_output;
        let spent = node(&env).get_raw_transaction(&txid, None).unwrap();
        let output = graph.get_txout(input.previous_output).unwrap();
        assert_eq!(output, &spent.output[vout as usize]);
    }
    assert_fees(&env, graph);
    env.shutdown();
}

fn test_addresses() -> Vec<Address> {
    (0u8..10)
        .map(|n| {
            let spk = ScriptBuf::new_p2wsh(&WScriptHash::from_byte_array([n; 32]));
            Address::from_script(&spk, Network::Regtest).unwrap()
        })
        .collect()
}
