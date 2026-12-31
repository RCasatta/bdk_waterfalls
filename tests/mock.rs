//! Tests against a mock server, for what can't be reproduced reliably with a real one.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bdk_wallet::bitcoin::{
    absolute, consensus::serialize, constants::genesis_block, transaction, Address, Amount,
    BlockHash, Network, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid,
};
use bdk_wallet::chain::local_chain::LocalChain;
use bdk_wallet::chain::spk_client::{FullScanRequest, SyncRequest};
use bdk_wallet::chain::{BlockId, CheckPoint};
use bdk_waterfalls::{waterfalls_client::Builder, BdkWaterfallsClient, Error};

const HASH_A: &str = "00000000000000000000000000000000000000000000000000000000000000aa";
const HASH_B: &str = "00000000000000000000000000000000000000000000000000000000000000bb";

/// Serve responses made by `respond` from the path and the number of the request.
fn serve<B: AsRef<[u8]>>(
    respond: impl Fn(&str, usize) -> (u16, B) + Send + 'static,
) -> (BdkWaterfallsClient, Arc<AtomicUsize>) {
    serve_with_headers(move |path, n| {
        let (status, body) = respond(path, n);
        (status, "", body)
    })
}

/// Like [`serve`], with also some headers, each ending with a new line, between status and body.
fn serve_with_headers<B: AsRef<[u8]>>(
    respond: impl Fn(&str, usize) -> (u16, &'static str, B) + Send + 'static,
) -> (BdkWaterfallsClient, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            // read also the body: closing the connection before would reset it
            let mut length = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap().to_lowercase();
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line.is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let path = request.split(' ').nth(1).unwrap();
            let (status, headers, body) = respond(path, requests.fetch_add(1, Ordering::SeqCst));
            let body = body.as_ref();
            write!(
                stream,
                "HTTP/1.1 {status} x\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });
    let client = Builder::new(&url).max_retries(1).build_blocking();
    let client = BdkWaterfallsClient::new(client, Network::Regtest).with_batch_size(1);
    (client, count)
}

fn empty_history(tip_height: u32, tip_hash: &str) -> (u16, String) {
    let body = format!(
        r#"{{"txs_seen":{{"addresses":[[]]}},"page":0,"tip_meta":{{"b":"{tip_hash}","t":1,"h":{tip_height}}}}}"#
    );
    (200, body)
}

fn genesis() -> CheckPoint {
    CheckPoint::new(BlockId {
        height: 0,
        hash: genesis_block(Network::Regtest).block_hash(),
    })
}

fn spks(n: u8) -> Vec<ScriptBuf> {
    // P2WPKH
    (0..n)
        .map(|i| ScriptBuf::from_bytes([&[0, 20], &[i; 20][..]].concat()))
        .collect()
}

/// The chain grows from block 10 to 11 between two responses. Then block 10 is `block_10`.
fn sync_with_tip_change(block_10: &'static str) -> Result<u32, Error> {
    let (client, _) = serve(move |path, n| match path {
        "/block-height/0" => (
            200,
            genesis_block(Network::Regtest).block_hash().to_string(),
        ),
        "/block-height/10" => (200, block_10.to_string()),
        "/block-height/11" => (200, HASH_B.to_string()),
        _ if n == 0 => empty_history(10, HASH_A),
        _ => empty_history(11, HASH_B),
    });
    let request = SyncRequest::builder().chain_tip(genesis()).spks(spks(2));
    let response = client.sync(request, 1, false)?;
    Ok(response.chain_update.unwrap().height())
}

#[test]
fn new_block_during_scan() {
    // the lowest tip, as the first script hasn't been checked in the last block
    assert_eq!(sync_with_tip_change(HASH_A).unwrap(), 10);
}

#[test]
fn reorg_during_scan() {
    let result = sync_with_tip_change(HASH_B);
    assert!(matches!(result, Err(Error::ChainChanged)));
}

#[test]
fn busy_server_is_retried() {
    let (client, count) = serve(|_, n| match n {
        0 => (503, "BlockchainChanged".to_string()),
        _ => empty_history(10, HASH_A),
    });
    let request = SyncRequest::builder().spks(spks(1));
    let _ = client.sync(request, 1, false).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);

    let (client, _) = serve(|_, _| (503, "BlockchainChanged".to_string()));
    let request = SyncRequest::builder().spks(spks(1));
    assert!(matches!(
        client.sync(request, 1, false),
        Err(Error::Client(_))
    ));
}

#[test]
fn script_without_address() {
    let (client, count) = serve(|_, _| empty_history(10, HASH_A));
    let request = SyncRequest::builder().spks([ScriptBuf::new_op_return([1])]);
    assert!(matches!(
        client.sync(request, 1, false),
        Err(Error::NonAddressScript(_))
    ));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn unknown_tx_is_not_retried() {
    let (client, count) = serve(|_, _| (404, "CannotFindTx".to_string()));
    let txid = HASH_A.parse().unwrap();
    assert!(client.fetch_tx(txid).unwrap().is_none());
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// A failure of the server must not be taken for an unknown transaction.
#[test]
fn unavailable_node_is_an_error() {
    let (client, count) = serve(|_, _| (503, "NodeUnavailable".to_string()));
    let txid = HASH_A.parse().unwrap();
    assert!(matches!(client.fetch_tx(txid), Err(Error::Client(_))));
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

fn tx(spent: OutPoint, outputs: &[ScriptBuf]) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: spent,
            ..Default::default()
        }],
        output: outputs
            .iter()
            .map(|spk| TxOut {
                value: Amount::from_sat(1_000),
                script_pubkey: spk.clone(),
            })
            .collect(),
    }
}

/// The headers with the block of a transaction, the one at height 102 with hash [`HASH_A`].
const BLOCK_HEADERS: &str = "X-Block-Height: 102\r\nX-Block-Hash: 00000000000000000000000000000000000000000000000000000000000000aa\r\nX-Block-Time: 7\r\n";

/// A server returning `tx` with `headers`, and `status` as its status.
fn serve_tx(
    tx: &Transaction,
    headers: &'static str,
    status: (u16, &'static str),
) -> (BdkWaterfallsClient, Arc<AtomicUsize>) {
    let raw = serialize(tx);
    serve_with_headers(move |path, _| match path.ends_with("/raw") {
        true => (200, headers, raw.clone()),
        false => (status.0, "", status.1.into()),
    })
}

#[test]
fn tx_and_status_in_a_request() {
    let tx = tx(OutPoint::null(), &spks(1));
    let txid = tx.compute_txid();
    let (client, count) = serve_tx(&tx, BLOCK_HEADERS, (200, r#"{"confirmed":false}"#));
    let (got, status) = client.get_tx_and_status(txid).unwrap().unwrap();
    assert_eq!(*got, tx);
    assert!(status.confirmed);
    assert_eq!(status.block_height, Some(102));
    assert_eq!(status.block_hash, Some(HASH_A.parse().unwrap()));
    assert_eq!(status.block_time, Some(7));
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // the transaction is now in the cache, its status is asked again
    assert_eq!(*client.fetch_tx(txid).unwrap().unwrap(), tx);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let (got, status) = client.get_tx_and_status(txid).unwrap().unwrap();
    assert_eq!(*got, tx);
    assert!(!status.confirmed);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn tx_and_status_without_the_block() {
    let tx = tx(OutPoint::null(), &spks(1));
    let txid = tx.compute_txid();
    let (client, count) = serve_tx(&tx, "", (200, r#"{"confirmed":false}"#));
    let (got, status) = client.get_tx_and_status(txid).unwrap().unwrap();
    assert_eq!(*got, tx);
    assert!(!status.confirmed);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn tx_and_status_of_unknown_tx() {
    let tx = tx(OutPoint::null(), &spks(1));
    let txid = tx.compute_txid();
    let (client, count) = serve(|_, _| (404, "CannotFindTx"));
    assert!(client.get_tx_and_status(txid).unwrap().is_none());
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // in the cache, but no longer in the mempool
    client.populate_tx_cache([tx]);
    assert!(client.get_tx_and_status(txid).unwrap().is_none());
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn tx_and_status_of_wrong_tx() {
    let tx = tx(OutPoint::null(), &spks(1));
    let (client, _) = serve_tx(&tx, BLOCK_HEADERS, (404, "CannotFindTx"));
    let txid = HASH_A.parse().unwrap();
    // twice, as the wrong transaction must not end in the cache
    for _ in 0..2 {
        let result = client.get_tx_and_status(txid);
        assert!(matches!(result, Err(Error::InvalidResponse(_))));
    }
}

fn block(height: u32) -> BlockHash {
    format!("{height:064x}").parse().unwrap()
}

fn block_id(height: u32) -> BlockId {
    let hash = block(height);
    BlockId { height, hash }
}

/// A server with a chain up to `tip`, where the hash of a block is [`block`] of its height, and some
/// transactions with the height they are confirmed at, 0 if they are in the mempool.
#[derive(Clone, Default)]
struct Server {
    tip: u32,
    histories: Vec<(ScriptBuf, Vec<(Txid, u32)>)>,
    txs: Vec<Transaction>,
    page_size: usize,
}

impl Server {
    fn respond(&self, path: &str) -> (u16, Vec<u8>) {
        if let Some(height) = path.strip_prefix("/block-height/") {
            return match height.parse::<u32>().unwrap() {
                0 => (200, genesis().hash().to_string().into()),
                h if h <= self.tip => (200, block(h).to_string().into()),
                _ => (404, vec![]),
            };
        }
        if path == "/tx" {
            return (200, vec![]);
        }
        if let Some(txid) = path.strip_suffix("/status") {
            let txid: Txid = txid.strip_prefix("/tx/").unwrap().parse().unwrap();
            let mut seen = self.histories.iter().flat_map(|(_, history)| history);
            return match seen.find(|(t, _)| *t == txid) {
                Some((_, 0)) => (200, r#"{"confirmed":false}"#.into()),
                Some((_, height)) => {
                    let status = serde_json::json!({
                        "confirmed": true, "block_height": height,
                        "block_hash": block(*height), "block_time": 1
                    });
                    (200, status.to_string().into())
                }
                None => (404, "CannotFindTx".into()),
            };
        }
        if let Some(txid) = path.strip_prefix("/tx/") {
            let txid: Txid = txid.strip_suffix("/raw").unwrap().parse().unwrap();
            return match self.txs.iter().find(|tx| tx.compute_txid() == txid) {
                Some(tx) => (200, serialize(tx)),
                None => (404, "CannotFindTx".into()),
            };
        }
        let query = path.strip_prefix("/v4/waterfalls?addresses=").unwrap();
        let (addresses, page) = query.split_once("&page=").unwrap_or((query, "0"));
        let size = self.page_size.max(1);
        let start = page.parse::<usize>().unwrap() * size;
        let mut has_more = vec![];
        let mut seen = vec![];
        for address in addresses.split(',') {
            let history = self.histories.iter().find(|(spk, _)| {
                Address::from_script(spk, Network::Regtest)
                    .unwrap()
                    .to_string()
                    == address
            });
            let history = history.map(|(_, h)| h.clone()).unwrap_or_default();
            if history.len() > start + size {
                has_more.push(address);
            }
            let page = history.iter().skip(start).take(size);
            seen.push(
                page.map(|(txid, height)| match height {
                    0 => serde_json::json!({"txid": txid, "height": 0}),
                    h => serde_json::json!({
                        "txid": txid, "height": h, "block_hash": block(*h), "block_timestamp": 1
                    }),
                })
                .collect::<Vec<_>>(),
            );
        }
        let body = serde_json::json!({
            "txs_seen": {"addresses": seen},
            "has_more": has_more,
            "page": 0,
            "tip_meta": {"b": block(self.tip), "t": 1, "h": self.tip},
        });
        (200, body.to_string().into())
    }

    fn serve(self) -> (BdkWaterfallsClient, Arc<AtomicUsize>) {
        serve(move |path, _| self.respond(path))
    }
}

fn op_return() -> ScriptBuf {
    ScriptBuf::new_op_return([1])
}

/// The two scripts are answered with different tips, and only the given one is in the final chain.
fn scan_forks(tips: [(u32, &'static str); 2], valid: &'static str) -> Result<(), Error> {
    let (client, _) = serve(move |path, n| match path.strip_prefix("/block-height/") {
        Some("0") => (200, genesis().hash().to_string()),
        Some(height) => match tips
            .iter()
            .find(|t| t.0.to_string() == height && t.1 == valid)
        {
            Some(_) => (200, valid.to_string()),
            None => (404, String::new()),
        },
        None => empty_history(tips[n].0, tips[n].1),
    });
    let request = SyncRequest::builder().chain_tip(genesis()).spks(spks(2));
    client.sync(request, 1, false).map(|_| ())
}

#[test]
fn responses_of_different_forks_are_not_mixed() {
    // the lowest tip is valid, the other isn't: the server rolls back blocks in a reorg
    let result = scan_forks([(11, HASH_A), (10, HASH_B)], HASH_B);
    assert!(matches!(result, Err(Error::ChainChanged)));
    // the same height, and the first one is valid
    let result = scan_forks([(10, HASH_B), (10, HASH_A)], HASH_B);
    assert!(matches!(result, Err(Error::ChainChanged)));
}

#[test]
fn server_behind_the_wallet() {
    let spk = spks(1).remove(0);
    let tx = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        std::slice::from_ref(&spk),
    );
    let txid = tx.compute_txid();
    let server = Server {
        tip: 104,
        histories: vec![(spk.clone(), vec![(txid, 103)])],
        txs: vec![tx],
        ..Default::default()
    };
    let (client, _) = server.serve();
    let mut chain = LocalChain::from_tip(genesis().insert(block_id(105))).unwrap();
    let request = SyncRequest::builder().chain_tip(chain.tip()).spks([spk]);
    let response = client.sync(request, 1, false).unwrap();
    chain.apply_update(response.chain_update.unwrap()).unwrap();
    assert_eq!(chain.tip().block_id(), block_id(105));
    // its block isn't in the chain yet
    assert_eq!(response.tx_update.anchors.len(), 1);
    let seen: Vec<_> = response.tx_update.seen_ats.iter().map(|s| s.0).collect();
    assert_eq!(seen, [txid]);
}

#[test]
fn tx_confirmed_during_scan_is_seen() {
    let spks = spks(2);
    let tx = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        &spks,
    );
    let txid = tx.compute_txid();
    let server = |tip, height| Server {
        tip,
        histories: spks
            .iter()
            .map(|s| (s.clone(), vec![(txid, height)]))
            .collect(),
        txs: vec![tx.clone()],
        ..Default::default()
    };
    let (before, after) = (server(10, 0), server(11, 11));
    let (client, _) = serve(move |path, n| if n == 0 { &before } else { &after }.respond(path));
    let request = SyncRequest::builder()
        .chain_tip(genesis())
        .spks(spks.clone());
    let response = client.sync(request, 1, false).unwrap();
    assert_eq!(response.chain_update.unwrap().height(), 10);
    assert_eq!(response.tx_update.anchors.len(), 1);
    assert_eq!(response.tx_update.seen_ats.len(), 1);
}

#[test]
fn unavailable_spending_tx_is_an_error() {
    let spk = spks(1).remove(0);
    let funding = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        std::slice::from_ref(&spk),
    );
    let outpoint = OutPoint::new(funding.compute_txid(), 0);
    let spending = tx(outpoint, &[op_return()]).compute_txid();
    for (height, fails) in [(2, true), (0, false)] {
        let server = Server {
            tip: 10,
            histories: vec![(spk.clone(), vec![(outpoint.txid, 1), (spending, height)])],
            txs: vec![funding.clone()],
            page_size: 25,
        };
        let result = server.serve().0.get_spending_tx(outpoint);
        match fails {
            true => assert!(matches!(result, Err(Error::MissingTx(t)) if t == spending)),
            // it has just left the mempool
            false => assert!(result.unwrap().is_none()),
        }
    }
}

#[test]
fn op_return_outputs() {
    let spk = spks(1).remove(0);
    let funding = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        std::slice::from_ref(&spk),
    );
    // no output has an address
    let burn = tx(OutPoint::new(funding.compute_txid(), 0), &[op_return()]);
    let txid = burn.compute_txid();
    let server = Server {
        tip: 10,
        histories: vec![(spk, vec![(funding.compute_txid(), 1), (txid, 2)])],
        txs: vec![funding, burn],
        page_size: 25,
    };
    let (client, _) = server.serve();
    let outpoint = OutPoint::new(txid, 0);
    assert!(client.get_spending_tx(outpoint).unwrap().is_none());
    let request = SyncRequest::<()>::builder().outpoints([outpoint]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(
        update.anchors.iter().map(|a| a.1).collect::<Vec<_>>(),
        [txid]
    );
}

#[test]
fn repeated_scripts_are_requested_once() {
    let spk = spks(1).remove(0);
    let funding = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        &vec![spk.clone(); 10],
    );
    let txid = funding.compute_txid();
    let server = Server {
        tip: 10,
        histories: vec![(spk, vec![(txid, 1)])],
        txs: vec![funding],
        page_size: 25,
    };
    let (client, count) = server.serve();
    let request = SyncRequest::<()>::builder().outpoints((0..10).map(|i| OutPoint::new(txid, i)));
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.txs.len(), 1);
    // the transaction and the history
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn broadcast_tx_is_not_evicted() {
    let spk = spks(1).remove(0);
    let tx = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        std::slice::from_ref(&spk),
    );
    let txid = tx.compute_txid();
    // the history is still without the transaction
    let (client, _) = Server::default().serve();
    let evicted = || {
        let request = SyncRequest::builder()
            .spks([spk.clone()])
            .expected_spk_txids([(spk.clone(), txid)]);
        let update = client.sync(request, 1, false).unwrap().tx_update;
        update.evicted_ats.len()
    };
    assert_eq!(evicted(), 1);
    client.broadcast(&tx).unwrap();
    assert_eq!(evicted(), 0);
}

/// Pages `[a, b]` and `[c]`: `a` leaves the mempool after the first is read, so `c` is in no page.
/// `d` is evicted.
#[test]
fn eviction_with_mempool_change_between_pages() {
    let spk = spks(1).remove(0);
    let mut txs: Vec<_> = (0..4)
        .map(|i| {
            let spent = OutPoint::new(block(1).to_string().parse().unwrap(), i);
            tx(spent, std::slice::from_ref(&spk))
        })
        .collect();
    let evicted = txs.pop().unwrap().compute_txid();
    let txids: Vec<_> = txs.iter().map(|tx| tx.compute_txid()).collect();
    let server = |seen: &[Txid]| Server {
        tip: 10,
        histories: vec![(spk.clone(), seen.iter().map(|t| (*t, 0)).collect())],
        txs: txs.clone(),
        page_size: 2,
    };
    let (before, after) = (server(&txids), server(&txids[1..]));
    // the first page is read twice: in the batch, and to read all the pages
    let (client, _) = serve(move |path, n| if n < 2 { &before } else { &after }.respond(path));
    let request = SyncRequest::builder()
        .spks([spk.clone()])
        .expected_spk_txids([txids[2], evicted].map(|txid| (spk.clone(), txid)));
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.txs.len(), 2);
    let got: Vec<_> = update.evicted_ats.iter().map(|s| s.0).collect();
    assert_eq!(got, [evicted]);
}

/// Only the scripts after the last revealed one count, and `stop_gap` of them are enough to stop.
#[test]
fn stop_gap_starts_after_last_revealed() {
    let all = spks(20);
    let used = tx(
        OutPoint::new(block(1).to_string().parse().unwrap(), 0),
        &[all[7].clone()],
    );
    let server = Server {
        tip: 10,
        histories: vec![(all[7].clone(), vec![(used.compute_txid(), 1)])],
        txs: vec![used],
        page_size: 25,
    };
    for (last_revealed, active) in [(None, None), (Some(3), None), (Some(4), Some(7))] {
        let (client, _) = server.clone().serve();
        let mut request =
            FullScanRequest::builder().spks_for_keychain(0, (0u32..).zip(all.clone()));
        if let Some(index) = last_revealed {
            request = request.last_revealed_for_keychain(0, index);
        }
        let response = client.full_scan(request, 3, 1, false).unwrap();
        assert_eq!(response.last_active_indices.get(&0).copied(), active);
    }
}

/// The first time a block arrives between the pages.
#[test]
fn pages_with_different_tips_are_read_again() {
    let spk = spks(1).remove(0);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let txs = vec![
        tx(spent, std::slice::from_ref(&spk)),
        tx(spent, &[op_return()]),
    ];
    let history = txs.iter().map(|tx| (tx.compute_txid(), 1)).collect();
    let after = Server {
        tip: 11,
        histories: vec![(spk.clone(), history)],
        txs,
        page_size: 1,
    };
    let before = Server {
        tip: 10,
        ..after.clone()
    };
    let (client, _) = serve(move |path, n| if n < 2 { &before } else { &after }.respond(path));
    let request = SyncRequest::builder().spks([spk]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.txs.len(), 2);
}

/// A server that ignores the page would make the scan go on for all the possible pages.
#[test]
fn repeated_pages_are_an_error() {
    let address = Address::from_script(&spks(1)[0], Network::Regtest).unwrap();
    let page = |ids: &[u32]| {
        let seen: Vec<_> = ids
            .iter()
            .map(|n| serde_json::json!({"txid": block(*n), "height": 0}))
            .collect();
        serde_json::json!({
            "txs_seen": {"addresses": [seen]},
            "has_more": [address.to_string()],
            "page": 0,
            "tip_meta": {"b": HASH_A, "t": 1, "h": 10},
        })
        .to_string()
    };
    // the same page again and again, two pages in turn, and empty pages: the first page is
    // requested twice, alone and with the others
    for (pages, expected) in [
        (vec![page(&[1, 2])], 3),
        (vec![page(&[1, 2]), page(&[3, 4])], 4),
        (vec![page(&[])], 3),
    ] {
        let (client, count) = serve(move |_, n| (200, pages[n % pages.len()].clone()));
        let request = SyncRequest::builder().spks(spks(1));
        let result = client.sync(request, 1, false);
        assert!(matches!(result, Err(Error::InvalidResponse(_))));
        assert_eq!(count.load(Ordering::SeqCst), expected);
    }
}

/// The pages overlap if a transaction enters or leaves the mempool meanwhile.
#[test]
fn overlapping_pages_are_accepted() {
    let spk = spks(1).remove(0);
    let txs: Vec<_> = (1..=3)
        .map(|n| {
            let spent = OutPoint::new(block(n).to_string().parse().unwrap(), 0);
            tx(spent, std::slice::from_ref(&spk))
        })
        .collect();
    let id = |i: usize| (txs[i].compute_txid(), 0);
    let history = vec![id(0), id(1), id(1), id(2)];
    let server = Server {
        tip: 10,
        histories: vec![(spk.clone(), history)],
        txs: txs.clone(),
        page_size: 2,
    };
    let (client, _) = server.serve();
    let update = client.sync(SyncRequest::builder().spks([spk]), 1, false);
    assert_eq!(update.unwrap().tx_update.txs.len(), 3);
}

/// 0 parallel requests must not make a scan skip what it has to look up.
#[test]
fn zero_parallel_requests() {
    let client = Builder::new("http://127.0.0.1:1")
        .max_retries(0)
        .build_blocking();
    let client = BdkWaterfallsClient::new(client, Network::Regtest);
    let txid: Txid = HASH_A.parse().unwrap();
    let full = FullScanRequest::builder().spks_for_keychain(0, (0u32..).zip(spks(1)));
    assert!(client.full_scan(full, 3, 0, false).is_err());
    for request in [
        SyncRequest::<()>::builder().txids([txid]),
        SyncRequest::<()>::builder().outpoints([OutPoint::new(txid, 0)]),
    ] {
        assert!(client.sync(request, 0, false).is_err());
    }
    let request = SyncRequest::builder().spks(spks(1));
    assert!(client.sync(request, 0, false).is_err());
}

/// The server is on another fork when the block in common is looked up.
#[test]
fn reorg_before_looking_up_the_agreement() {
    let (client, _) = serve(|path, _| match path {
        "/block-height/0" => (200, genesis().hash().to_string()),
        "/block-height/10" => (200, HASH_B.to_string()),
        _ => empty_history(10, HASH_A),
    });
    let request = SyncRequest::builder().chain_tip(genesis()).spks(spks(1));
    let result = client.sync(request, 1, false);
    assert!(matches!(result, Err(Error::ChainChanged)));
}

#[test]
fn confirmed_spending_tx_is_preferred() {
    let spk = spks(1).remove(0);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let funding = tx(spent, std::slice::from_ref(&spk));
    let outpoint = OutPoint::new(funding.compute_txid(), 0);
    let a = tx(outpoint, &[op_return()]);
    let b = tx(outpoint, std::slice::from_ref(&spk));
    for (confirmed, conflicting) in [(&a, &b), (&b, &a)] {
        let history = [(&funding, 1), (confirmed, 2), (conflicting, 0)];
        let server = Server {
            tip: 10,
            histories: vec![(
                spk.clone(),
                history
                    .map(|(tx, height)| (tx.compute_txid(), height))
                    .into(),
            )],
            txs: vec![funding.clone(), a.clone(), b.clone()],
            page_size: 25,
        };
        let (txid, status) = server.serve().0.get_spending_tx(outpoint).unwrap().unwrap();
        assert_eq!(txid, confirmed.compute_txid());
        assert!(status.confirmed);
    }
}

#[test]
fn replaced_tx_in_a_cached_history_is_not_seen() {
    let spk = spks(1).remove(0);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let original = tx(spent, std::slice::from_ref(&spk));
    let bump = tx(spent, &[spk.clone(), op_return()]);
    // it would bring back the original one
    let child = tx(
        OutPoint::new(original.compute_txid(), 0),
        std::slice::from_ref(&spk),
    );
    let history = [&original, &child].map(|tx| tx.compute_txid());
    let server = |height| Server {
        tip: 10,
        histories: vec![(spk.clone(), history.map(|txid| (txid, height)).into())],
        txs: vec![original.clone(), child.clone()],
        page_size: 25,
    };
    let sync = |client: &BdkWaterfallsClient| {
        let request = SyncRequest::builder().spks([spk.clone()]);
        client.sync(request, 1, false).unwrap().tx_update
    };
    let (client, _) = server(0).serve();
    client.broadcast(&original).unwrap();
    assert_eq!(sync(&client).seen_ats.len(), 2);
    client.broadcast(&bump).unwrap();
    assert!(sync(&client).seen_ats.is_empty());

    // the original one is confirmed instead
    let (client, _) = server(5).serve();
    client.broadcast(&bump).unwrap();
    assert_eq!(sync(&client).anchors.len(), 2);
}

#[test]
fn sync_of_tx_with_unknown_parent() {
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let tx = tx(spent, &[op_return()]);
    let (client, _) = Server::default().serve();
    client.populate_tx_cache([tx.clone()]);
    let request = SyncRequest::<()>::builder().txids([tx.compute_txid()]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert!(update.txs.is_empty());
}

/// Sync `spk` twice after the broadcasts: with `history` in the mempool, and with none of the
/// `expected` transactions. Return the transactions seen by the first and evicted by the second.
fn sync_after_broadcasts(
    broadcasts: &[&Transaction],
    history: &[&Transaction],
    expected: &[&Transaction],
) -> (Vec<Txid>, Vec<Txid>) {
    let spk = spks(1).remove(0);
    let ids = |txs: &[&Transaction]| txs.iter().map(|tx| tx.compute_txid()).collect::<Vec<_>>();
    let seen = Server {
        tip: 10,
        histories: vec![(
            spk.clone(),
            ids(history).into_iter().map(|t| (t, 0)).collect(),
        )],
        txs: history.iter().map(|tx| (*tx).clone()).collect(),
        page_size: 25,
    };
    let empty = Server::default();
    let first = std::sync::atomic::AtomicBool::new(true);
    let (client, _) = serve(move |path, _| {
        let is_history = path.starts_with("/v4");
        match is_history && !first.swap(false, Ordering::SeqCst) {
            true => empty.respond(path),
            false => seen.respond(path),
        }
    });
    for tx in broadcasts {
        client.broadcast(tx).unwrap();
    }
    let request = SyncRequest::builder().spks([spk.clone()]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    let mut seen: Vec<_> = update.seen_ats.iter().map(|s| s.0).collect();
    seen.sort();
    let request = SyncRequest::builder()
        .spks([spk.clone()])
        .expected_spk_txids(ids(expected).into_iter().map(|t| (spk.clone(), t)));
    let update = client.sync(request, 1, false).unwrap().tx_update;
    let mut evicted: Vec<_> = update.evicted_ats.iter().map(|s| s.0).collect();
    evicted.sort();
    (seen, evicted)
}

fn sorted_ids(txs: &[&Transaction]) -> Vec<Txid> {
    let mut ids: Vec<_> = txs.iter().map(|tx| tx.compute_txid()).collect();
    ids.sort();
    ids
}

#[test]
fn bump_of_the_parent_of_a_broadcast() {
    let spk = spks(1).remove(0);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let parent = tx(spent, std::slice::from_ref(&spk));
    let child = tx(
        OutPoint::new(parent.compute_txid(), 0),
        std::slice::from_ref(&spk),
    );
    let bump = tx(spent, &[spk.clone(), op_return()]);
    let all = [&parent, &child, &bump];

    // not replaced: both are seen, and none is evicted
    let both = [&parent, &child];
    let (seen, evicted) = sync_after_broadcasts(&both, &both, &both);
    assert_eq!(seen, sorted_ids(&both));
    assert!(evicted.is_empty());

    // with the parent in the history or not
    for history in [&both[..], &both[1..]] {
        let (seen, evicted) = sync_after_broadcasts(&all, history, &all);
        assert!(seen.is_empty());
        assert_eq!(evicted, sorted_ids(&both));
    }
}

/// The last transaction doesn't conflict with the first, which has been replaced by the second.
#[test]
fn chain_of_bumps_with_different_inputs() {
    let spk = spks(1).remove(0);
    let x = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let y = OutPoint::new(block(1).to_string().parse().unwrap(), 1);
    let first = tx(x, std::slice::from_ref(&spk));
    let mut second = tx(x, std::slice::from_ref(&spk));
    second.input.push(TxIn {
        previous_output: y,
        ..Default::default()
    });
    let third = tx(y, std::slice::from_ref(&spk));
    let all = [&first, &second, &third];
    let (seen, evicted) = sync_after_broadcasts(&all, &all, &all);
    assert_eq!(seen, sorted_ids(&[&third]));
    assert_eq!(evicted, sorted_ids(&[&first, &second]));
}

#[test]
fn broadcast_during_a_scan() {
    let spks = spks(2);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let original = tx(spent, &spks[..1]);
    let bump = tx(spent, &[spks[0].clone(), op_return()]);
    let server = Server {
        tip: 10,
        histories: vec![(spks[0].clone(), vec![(original.compute_txid(), 0)])],
        txs: vec![original],
        page_size: 25,
    };
    let (started, scanning) = std::sync::mpsc::channel();
    let (client, _) = serve(move |path, n| {
        if n == 0 {
            started.send(()).unwrap();
            // the broadcast is served before the second script
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        server.respond(path)
    });
    std::thread::scope(|scope| {
        let request = SyncRequest::builder().spks(spks.clone());
        let sync = scope.spawn(|| client.sync(request, 1, false).unwrap().tx_update);
        scanning.recv().unwrap();
        client.broadcast(&bump).unwrap();
        assert!(sync.join().unwrap().seen_ats.is_empty());
    });
}

#[test]
fn refused_broadcast_has_no_effect() {
    let spk = spks(1).remove(0);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let tx = tx(spent, std::slice::from_ref(&spk));
    let (client, _) = serve(|path, _| match path {
        "/tx" => (400, b"refused".to_vec()),
        _ => Server::default().respond(path),
    });
    assert!(client.broadcast(&tx).is_err());
    let request = SyncRequest::builder()
        .spks([spk.clone()])
        .expected_spk_txids([(spk, tx.compute_txid())]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.evicted_ats.len(), 1);
}

/// A replaced transaction is confirmed in place of its replacement.
#[test]
fn replacement_that_loses() {
    let spks = spks(2);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let parent = tx(spent, &spks[..1]);
    let bump = tx(spent, &[spks[0].clone(), op_return()]);
    let child = tx(OutPoint::new(parent.compute_txid(), 0), &spks[1..]);
    let (parent_id, child_id) = (parent.compute_txid(), child.compute_txid());
    let server = |child_history| Server {
        tip: 10,
        histories: vec![
            (spks[0].clone(), vec![(parent_id, 5)]),
            (spks[1].clone(), child_history),
        ],
        txs: vec![parent.clone(), child.clone()],
        page_size: 25,
    };

    // the child was already known
    let (client, _) = server(vec![(child_id, 0)]).serve();
    client.populate_tx_cache([parent.clone(), child.clone()]);
    client.broadcast(&bump).unwrap();
    let request = SyncRequest::builder().spks(spks.clone());
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.anchors.len(), 1);
    let seen: Vec<_> = update.seen_ats.iter().map(|s| s.0).collect();
    assert_eq!(seen, [child_id]);

    // the child is broadcast later, and the scan doesn't include the parent
    let (client, _) = server(vec![]).serve();
    client.populate_tx_cache([parent.clone()]);
    client.broadcast(&bump).unwrap();
    client.broadcast(&child).unwrap();
    let request = SyncRequest::builder()
        .spks([spks[1].clone()])
        .expected_spk_txids([(spks[1].clone(), child_id)]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert!(update.evicted_ats.is_empty());
}

/// The replaced transaction is downloaded after the broadcast, then the replacement is replaced by
/// one that doesn't conflict with the first.
#[test]
fn replaced_tx_known_later() {
    let spk = spks(1).remove(0);
    let x = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let y = OutPoint::new(block(1).to_string().parse().unwrap(), 1);
    let first = tx(x, std::slice::from_ref(&spk));
    let mut second = tx(x, std::slice::from_ref(&spk));
    second.input.push(TxIn {
        previous_output: y,
        ..Default::default()
    });
    let third = tx(y, std::slice::from_ref(&spk));
    let server = Server {
        tip: 10,
        histories: vec![(spk.clone(), vec![(first.compute_txid(), 0)])],
        txs: vec![first],
        page_size: 25,
    };
    let (client, _) = server.serve();
    for tx in [&second, &third] {
        client.broadcast(tx).unwrap();
        let request = SyncRequest::builder().spks([spk.clone()]);
        let update = client.sync(request, 1, false).unwrap().tx_update;
        assert!(update.seen_ats.is_empty());
    }
}

/// All the coinbase transactions have the same, null, previous output.
#[test]
fn coinbases_do_not_conflict() {
    let spk = spks(1).remove(0);
    let coinbase = |value| {
        let mut coinbase = tx(OutPoint::null(), std::slice::from_ref(&spk));
        coinbase.output[0].value = Amount::from_sat(value);
        coinbase
    };
    let coinbases = [coinbase(1), coinbase(2)];
    let spending = coinbases.each_ref().map(|coinbase| {
        let spent = OutPoint::new(coinbase.compute_txid(), 0);
        tx(spent, std::slice::from_ref(&spk))
    });
    let server = Server {
        tip: 10,
        histories: vec![(
            spk.clone(),
            spending.iter().map(|tx| (tx.compute_txid(), 0)).collect(),
        )],
        txs: spending.to_vec(),
        page_size: 25,
    };
    let (client, _) = server.serve();
    client.populate_tx_cache(coinbases);
    client.broadcast(&spending[0]).unwrap();
    let request = SyncRequest::builder().spks([spk]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert_eq!(update.seen_ats.len(), 2);
}

/// The parent of a broadcast loses to a confirmed transaction: neither has effect any more.
#[test]
fn broadcast_with_a_parent_that_loses() {
    let spk = spks(1).remove(0);
    let x = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let y = OutPoint::new(block(1).to_string().parse().unwrap(), 1);
    let mut parent = tx(x, std::slice::from_ref(&spk));
    parent.input.push(TxIn {
        previous_output: y,
        ..Default::default()
    });
    let child = tx(
        OutPoint::new(parent.compute_txid(), 0),
        std::slice::from_ref(&spk),
    );
    let confirmed = tx(x, std::slice::from_ref(&spk));
    let other = tx(y, std::slice::from_ref(&spk));
    let server = Server {
        tip: 10,
        histories: vec![(
            spk.clone(),
            vec![(confirmed.compute_txid(), 5), (other.compute_txid(), 0)],
        )],
        txs: vec![confirmed, other.clone()],
        page_size: 25,
    };
    let (client, _) = server.serve();
    client.broadcast(&parent).unwrap();
    client.broadcast(&child).unwrap();
    let request = SyncRequest::builder()
        .spks([spk.clone()])
        .expected_spk_txids([(spk, child.compute_txid())]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    let seen: Vec<_> = update.seen_ats.iter().map(|s| s.0).collect();
    assert_eq!(seen, [other.compute_txid()]);
    assert_eq!(update.evicted_ats.len(), 1);
}

/// The node has accepted the child, so it has also the parent.
#[test]
fn parent_of_a_broadcast_is_not_evicted() {
    let spk = spks(1).remove(0);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let parent = tx(spent, std::slice::from_ref(&spk));
    let child = tx(
        OutPoint::new(parent.compute_txid(), 0),
        std::slice::from_ref(&spk),
    );
    let (client, _) = Server::default().serve();
    client.populate_tx_cache([parent.clone()]);
    client.broadcast(&child).unwrap();
    let request = SyncRequest::builder()
        .spks([spk.clone()])
        .expected_spk_txids([(spk, parent.compute_txid())]);
    let update = client.sync(request, 1, false).unwrap().tx_update;
    assert!(update.evicted_ats.is_empty());
}

/// A transaction and its child are in the mempool for the first response, then a conflicting one is
/// confirmed in a block after the tip of the update.
#[test]
fn conflict_confirmed_during_scan() {
    let spks = spks(2);
    let spent = OutPoint::new(block(1).to_string().parse().unwrap(), 0);
    let replaced = tx(spent, &spks[..1]);
    let child = tx(OutPoint::new(replaced.compute_txid(), 0), &spks[..1]);
    let confirmed = tx(spent, &spks[1..]);
    let txid = confirmed.compute_txid();
    let before = Server {
        tip: 10,
        histories: vec![(
            spks[0].clone(),
            [&replaced, &child].map(|tx| (tx.compute_txid(), 0)).into(),
        )],
        txs: vec![],
        page_size: 25,
    };
    let after = Server {
        tip: 11,
        histories: vec![(spks[1].clone(), vec![(txid, 11)])],
        txs: vec![replaced, child, confirmed],
        page_size: 25,
    };
    let (client, _) = serve(move |path, n| if n == 0 { &before } else { &after }.respond(path));
    let request = SyncRequest::builder().chain_tip(genesis()).spks(spks);
    let response = client.sync(request, 1, false).unwrap();
    assert_eq!(response.chain_update.unwrap().height(), 10);
    let seen: Vec<_> = response.tx_update.seen_ats.iter().map(|s| s.0).collect();
    assert_eq!(seen, [txid]);
}
