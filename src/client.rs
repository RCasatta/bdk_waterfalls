use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bdk_core::bitcoin::hashes::Hash;
use bdk_core::bitcoin::{
    Address, BlockHash, Network, OutPoint, ScriptBuf, Transaction, Txid, WScriptHash,
};
use bdk_core::spk_client::{FullScanRequest, FullScanResponse, SyncRequest, SyncResponse};
use bdk_core::{BlockId, CheckPoint, ConfirmationBlockTime, TxUpdate};
use waterfalls_client::api::{BlockMeta, TxSeen};
use waterfalls_client::{BlockingClient, TxStatus};

use crate::{api, Error};

/// Default of [`BdkWaterfallsClient::with_batch_size`], the default limit of the server.
pub const DEFAULT_BATCH_SIZE: usize = 100;

/// How many times the history of an address is read again because a block arrived between pages.
const PAGING_ATTEMPTS: u32 = 5;

/// Wait before reading a history again, doubled every time. The total is more than the time the
/// responses are cached for by default (5 seconds).
const PAGING_BACKOFF: Duration = Duration::from_millis(500);

/// For how long a transaction broadcast by the client isn't considered evicted if it's missing, nor
/// replaced by a conflicting one in the mempool: the history may be a cached one, or the server may
/// not have seen the transaction yet.
const BROADCAST_GRACE: Duration = Duration::from_secs(30);

/// For how long the broadcasts are remembered: [`BROADCAST_GRACE`] is counted from the start of a
/// scan, so it must be more than the time a scan takes.
const BROADCAST_RETENTION: Duration = Duration::from_secs(60 * 60);

/// Wrapper of a [`BlockingClient`] providing updates for BDK structures.
///
/// It caches the transactions it downloads, since the server reports the histories as txids: keep
/// it for the lifetime of the wallet, and call [`populate_tx_cache`](Self::populate_tx_cache) when
/// creating it for a wallet that already has transactions.
#[derive(Debug)]
pub struct BdkWaterfallsClient {
    /// The wrapped client.
    pub inner: BlockingClient,
    network: Network,
    batch_size: usize,
    tx_cache: Mutex<HashMap<Txid, Arc<Transaction>>>,
    /// The transactions broadcast in the last [`BROADCAST_RETENTION`], in order.
    broadcasts: Mutex<Vec<(Instant, Arc<Transaction>)>>,
}

/// The chain tips a set of responses refers to.
#[derive(Default)]
struct Tips(BTreeMap<u32, BlockHash>);

impl Tips {
    fn add(&mut self, tip: BlockMeta) -> Result<(), Error> {
        match self.0.insert(tip.h, tip.b) {
            Some(other) if other != tip.b => Err(Error::ChainChanged),
            _ => Ok(()),
        }
    }

    /// The lowest one, so that no block is considered scanned when it isn't.
    fn lowest(&self) -> Option<BlockId> {
        let (&height, &hash) = self.0.first_key_value()?;
        Some(BlockId { height, hash })
    }
}

/// The history of a script.
#[derive(Clone)]
struct History {
    txs: Arc<Vec<TxSeen>>,
    /// Whether transactions may be missing. The mempool entries come last, so if one leaves the
    /// mempool while the pages are read, the following ones move to a page already read. Nothing
    /// in the responses tells it.
    lossy: bool,
}

/// Which transactions the histories may be wrong about, see [`mempool_changes`].
#[derive(Default)]
struct MempoolChanges {
    /// The transactions broadcast and their ancestors, not replaced by a later broadcast.
    sent: HashSet<Txid>,
    /// The known transactions replaced by a confirmed one or by a broadcast, even if by one
    /// replaced in turn, and their descendants.
    replaced: HashSet<Txid>,
}

/// The effects on the `known` transactions of the `confirmed` ones, and of `broadcasts` in the order
/// they were made.
///
/// A broadcast has no effect if it conflicts with a confirmed transaction, or if one of its
/// ancestors does.
fn mempool_changes(
    broadcasts: &[Arc<Transaction>],
    known: &HashMap<Txid, Arc<Transaction>>,
    confirmed: &HashSet<Txid>,
) -> MempoolChanges {
    // the known transactions conflicting with the `valid` ones, and their descendants
    let conflicting = |valid: &HashSet<Txid>| -> HashSet<Txid> {
        let spent: HashSet<OutPoint> = valid
            .iter()
            .filter_map(|txid| known.get(txid))
            .flat_map(|tx| tx.input.iter().map(|i| i.previous_output))
            // all the coinbase transactions have it, and they don't conflict
            .filter(|outpoint| !outpoint.is_null())
            .collect();
        let mut conflicts: HashSet<Txid> = HashSet::new();
        loop {
            let before = conflicts.len();
            for (txid, tx) in known {
                let mut inputs = tx.input.iter().map(|i| i.previous_output);
                if !valid.contains(txid)
                    && !confirmed.contains(txid)
                    && inputs.any(|o| spent.contains(&o) || conflicts.contains(&o.txid))
                {
                    conflicts.insert(*txid);
                }
            }
            if conflicts.len() == before {
                return conflicts;
            }
        }
    };

    let invalid = conflicting(confirmed);
    let mut changes = MempoolChanges::default();
    for tx in broadcasts {
        // the node accepted it, so also its ancestors are valid
        let mut valid = HashSet::new();
        let mut to_visit = vec![tx.compute_txid()];
        while let Some(txid) = to_visit.pop() {
            if let Some(tx) = known.get(&txid).filter(|_| valid.insert(txid)) {
                to_visit.extend(tx.input.iter().map(|i| i.previous_output.txid));
            }
        }
        if !valid.is_disjoint(&invalid) {
            continue;
        }
        let conflicts = conflicting(&valid);
        changes.sent.retain(|txid| !conflicts.contains(txid));
        changes.replaced.extend(conflicts);
        changes.replaced.retain(|txid| !valid.contains(txid));
        changes.sent.extend(valid);
    }
    changes.replaced.extend(invalid);
    changes
}

/// What has been found so far by a scan.
struct Scan {
    tips: Tips,
    /// Position of the transactions found, `None` if in the mempool.
    seen: BTreeMap<Txid, Option<ConfirmationBlockTime>>,
    /// Transactions that were expected in the history of a script and aren't there.
    missing: HashSet<Txid>,
    /// The scan can take longer than [`BROADCAST_GRACE`], which is counted from here.
    started: Instant,
}

impl Scan {
    fn new() -> Self {
        Self {
            tips: Tips::default(),
            seen: BTreeMap::new(),
            missing: HashSet::new(),
            started: Instant::now(),
        }
    }

    fn add_history(&mut self, history: &[TxSeen]) -> Result<(), Error> {
        for tx_seen in history {
            self.add_tx(tx_seen.txid, anchor(tx_seen)?);
        }
        Ok(())
    }

    fn add_tx(&mut self, txid: Txid, anchor: Option<ConfirmationBlockTime>) {
        // it may be confirmed between two responses, or for a reorg be in another block, in which
        // case the scan fails when checking the tips
        let entry = self.seen.entry(txid).or_default();
        *entry = entry.or(anchor);
    }
}

struct Keychain<K> {
    keychain: K,
    last_revealed: Option<u32>,
    consecutive_unused: usize,
    last_active: Option<u32>,
    done: bool,
}

impl BdkWaterfallsClient {
    /// Wrap `client`, connected to a server for the given `network`.
    ///
    /// The network is needed to encode scripts as addresses. A server on another network is
    /// reported as an error by the scans of a request with a chain tip.
    pub fn new(client: BlockingClient, network: Network) -> Self {
        Self {
            inner: client,
            network,
            batch_size: DEFAULT_BATCH_SIZE,
            tx_cache: Default::default(),
            broadcasts: Default::default(),
        }
    }

    /// Set how many addresses to ask for in a request, which must not be over the limit of the
    /// server (`--max-addresses`). Default is [`DEFAULT_BATCH_SIZE`].
    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    /// Insert transactions into the cache, so that they are not downloaded.
    pub fn populate_tx_cache(&self, txs: impl IntoIterator<Item = impl Into<Arc<Transaction>>>) {
        let mut cache = self.tx_cache.lock().unwrap();
        for tx in txs {
            let tx = tx.into();
            cache.insert(tx.compute_txid(), tx);
        }
    }

    /// Scan the scripts of the keychains of `request`, each until `stop_gap` consecutive ones have
    /// no history (0 is treated as 1).
    ///
    /// The scripts of all the keychains are requested together, filling the batches (see
    /// [`with_batch_size`](Self::with_batch_size)). So more than `stop_gap` unused scripts may be
    /// checked, and transactions found after a gap larger than that are included.
    ///
    /// `parallel_requests` is the maximum number of concurrent requests. `fetch_prev_txouts` is
    /// whether to get also the outputs spent by the transactions found: it may download many more
    /// transactions. They are needed, for the transactions with inputs of others, to calculate the
    /// fee and by `bdk_wallet` to verify taproot signatures: without them it rejects an unconfirmed
    /// payjoin or coinjoin spending a taproot output of the wallet.
    pub fn full_scan<K: Ord + Clone>(
        &self,
        request: impl Into<FullScanRequest<K>>,
        stop_gap: usize,
        parallel_requests: usize,
        fetch_prev_txouts: bool,
    ) -> Result<FullScanResponse<K>, Error> {
        let mut request: FullScanRequest<K> = request.into();
        let stop_gap = stop_gap.max(1);
        let mut scan = Scan::new();
        let mut keychains: Vec<_> = request
            .keychains()
            .into_iter()
            .map(|keychain| Keychain {
                last_revealed: request.last_revealed(&keychain),
                keychain,
                consecutive_unused: 0,
                last_active: None,
                done: false,
            })
            .collect();

        loop {
            let active = keychains.iter().filter(|k| !k.done).count();
            if active == 0 {
                break;
            }
            let take = (self.batch_size / active).max(1);
            let mut positions = vec![];
            let mut spks = vec![];
            for (i, k) in keychains.iter_mut().enumerate().filter(|(_, k)| !k.done) {
                let before = spks.len();
                for (index, spk) in request.iter_spks(k.keychain.clone()).take(take) {
                    positions.push((i, index));
                    spks.push(spk);
                }
                k.done = spks.len() - before < take;
            }

            let histories = self.histories(&spks, parallel_requests, &mut scan.tips)?;
            for ((i, index), history) in positions.into_iter().zip(histories) {
                let k = &mut keychains[i];
                if !history.txs.is_empty() {
                    k.consecutive_unused = 0;
                    k.last_active = Some(index);
                } else if k.last_revealed.is_none_or(|revealed| index > revealed) {
                    k.consecutive_unused += 1;
                }
                scan.add_history(&history.txs)?;
            }
            for k in keychains.iter_mut() {
                k.done |= k.consecutive_unused >= stop_gap;
            }
        }

        let (tx_update, chain_update) = self.finish(
            scan,
            request.start_time(),
            request.chain_tip(),
            parallel_requests,
            fetch_prev_txouts,
        )?;
        Ok(FullScanResponse {
            tx_update,
            chain_update,
            last_active_indices: keychains
                .into_iter()
                .filter_map(|k| Some((k.keychain, k.last_active?)))
                .collect(),
        })
    }

    /// Sync the scripts, txids and outpoints of `request`.
    ///
    /// Refer to [`full_scan`](Self::full_scan) for the other parameters.
    ///
    /// Scripts are what the server is made for. Txids and outpoints are looked up in the history of
    /// an address of the transaction, taking a few more requests.
    pub fn sync<I: 'static>(
        &self,
        request: impl Into<SyncRequest<I>>,
        parallel_requests: usize,
        fetch_prev_txouts: bool,
    ) -> Result<SyncResponse, Error> {
        let mut request: SyncRequest<I> = request.into();
        let mut scan = Scan::new();

        let (spks, expected): (Vec<_>, Vec<_>) = request
            .iter_spks_with_expected_txids()
            .map(|s| (s.spk, s.expected_txids))
            .unzip();
        let histories = self.histories(&spks, parallel_requests, &mut scan.tips)?;
        let mut unsure = vec![];
        for (history, expected) in histories.iter().zip(expected) {
            let got: HashSet<_> = history.txs.iter().map(|t| t.txid).collect();
            let missing = expected.into_iter().filter(|txid| !got.contains(txid));
            match history.lossy {
                true => unsure.extend(missing),
                false => scan.missing.extend(missing),
            }
            scan.add_history(&history.txs)?;
        }
        let statuses = parallel(&unsure, parallel_requests, |t| self.get_tx_status(*t))?;
        let unknown = unsure
            .into_iter()
            .zip(statuses)
            .filter(|(_, s)| s.is_none());
        scan.missing.extend(unknown.map(|(txid, _)| txid));

        let outpoints: BTreeSet<OutPoint> = request.iter_outpoints().collect();
        let unspendable = self.scan_outpoints(outpoints, parallel_requests, &mut scan)?;

        let txids: BTreeSet<Txid> = request.iter_txids().chain(unspendable).collect();
        self.scan_txids(txids, parallel_requests, &mut scan)?;

        let (tx_update, chain_update) = self.finish(
            scan,
            request.start_time(),
            request.chain_tip(),
            parallel_requests,
            fetch_prev_txouts,
        )?;
        Ok(SyncResponse {
            tx_update,
            chain_update,
        })
    }

    /// Get a transaction, from the cache if it's there, `None` if the server doesn't know it.
    ///
    /// A transaction in the cache may no longer be in the chain nor in the mempool, see
    /// [`get_tx_status`](Self::get_tx_status).
    pub fn fetch_tx(&self, txid: Txid) -> Result<Option<Arc<Transaction>>, Error> {
        if let Some(tx) = self.tx_cache.lock().unwrap().get(&txid) {
            return Ok(Some(tx.clone()));
        }
        let Some(tx) = self.inner.get_tx(&txid)? else {
            return Ok(None);
        };
        Ok(Some(self.cache_tx(txid, tx)?))
    }

    /// Add to the cache the transaction the server returned for `txid`, after checking it's that one.
    fn cache_tx(&self, txid: Txid, tx: Transaction) -> Result<Arc<Transaction>, Error> {
        if tx.compute_txid() != txid {
            return Err(Error::InvalidResponse(format!("wrong transaction {txid}")));
        }
        let tx = Arc::new(tx);
        self.tx_cache.lock().unwrap().insert(txid, tx.clone());
        Ok(tx)
    }

    /// Get a transaction, from the cache if it's there, and its status, `None` if it's neither in
    /// the chain nor in the mempool.
    ///
    /// It takes one request if the transaction is in the cache, for the status only, or if the
    /// server returns the status with the transaction. The server does it from version 0.13, when the
    /// block is too deep to be reorged out. Otherwise it takes two requests, like
    /// [`fetch_tx`](Self::fetch_tx) and [`get_tx_status`](Self::get_tx_status).
    pub fn get_tx_and_status(
        &self,
        txid: Txid,
    ) -> Result<Option<(Arc<Transaction>, TxStatus)>, Error> {
        let cached = self.tx_cache.lock().unwrap().get(&txid).cloned();
        let tx = match cached {
            Some(tx) => tx,
            None => {
                let Some((tx, status)) = self.inner.get_tx_and_status(&txid)? else {
                    return Ok(None);
                };
                let tx = self.cache_tx(txid, tx)?;
                if let Some(status) = status {
                    return Ok(Some((tx, status)));
                }
                tx
            }
        };
        Ok(self.get_tx_status(txid)?.map(|status| (tx, status)))
    }

    /// Get whether a transaction is confirmed and where, `None` if it's neither in the chain nor in
    /// the mempool.
    ///
    /// A transaction is found right after its broadcast, while a sync may include it later.
    pub fn get_tx_status(&self, txid: Txid) -> Result<Option<TxStatus>, Error> {
        Ok(self.inner.get_tx_status(&txid)?)
    }

    /// Get the transaction spending an output and its status, `None` if the output is unspent or
    /// doesn't exist.
    ///
    /// If the history of the address doesn't fit in a response of the server, an unconfirmed spend may
    /// occasionally be missed, when another transaction leaves the mempool meanwhile.
    pub fn get_spending_tx(&self, outpoint: OutPoint) -> Result<Option<(Txid, TxStatus)>, Error> {
        let mut scan = Scan::new();
        self.scan_outpoints([outpoint].into(), 1, &mut scan)?;
        Ok(scan
            .seen
            .into_iter()
            .filter(|(txid, _)| *txid != outpoint.txid)
            // a conflicting one may still be in the mempool of the server
            .max_by_key(|(_, anchor)| anchor.is_some())
            .map(|(txid, anchor)| (txid, tx_status(anchor))))
    }

    /// Get the fee rate estimates, in sat/vB, by confirmation target in blocks.
    pub fn get_fee_estimates(&self) -> Result<HashMap<u16, f64>, Error> {
        Ok(self.inner.get_fee_estimates()?)
    }

    /// Broadcast a transaction.
    ///
    /// For the next 30 seconds the updates of this client don't report it as evicted, nor the
    /// transactions it replaces as seen. The responses of the server may be cached ones, from before
    /// the broadcast. It works for the replaced transactions in the cache, see
    /// [`populate_tx_cache`](Self::populate_tx_cache).
    pub fn broadcast(&self, tx: &Transaction) -> Result<(), Error> {
        self.inner.broadcast(tx)?;
        let tx = Arc::new(tx.clone());
        self.populate_tx_cache([tx.clone()]);
        let mut broadcasts = self.broadcasts.lock().unwrap();
        broadcasts.retain(|(at, _)| at.elapsed() < BROADCAST_RETENTION);
        broadcasts.push((Instant::now(), tx));
        Ok(())
    }

    /// Add to `scan` the given transactions, the ones the server knows.
    ///
    /// [`get_tx_status`](Self::get_tx_status) would be simpler, but it doesn't return the tip it
    /// refers to, needed to detect a reorg during the scan, and takes a transaction at a time.
    fn scan_txids(
        &self,
        txids: BTreeSet<Txid>,
        parallel_requests: usize,
        scan: &mut Scan,
    ) -> Result<(), Error> {
        let txids: Vec<_> = txids
            .into_iter()
            .filter(|txid| !scan.seen.contains_key(txid))
            .collect();
        let mut found = vec![];
        let mut spks = vec![];
        for tx in parallel(&txids, parallel_requests, |txid| self.fetch_tx(*txid))? {
            let Some(tx) = tx else { continue };
            let Some(spk) = self.indexed_spk(&tx)? else {
                continue;
            };
            spks.push(spk);
            found.push(tx.compute_txid());
        }
        let histories = self.histories(&spks, parallel_requests, &mut scan.tips)?;
        for (txid, history) in found.into_iter().zip(histories) {
            if let Some(tx_seen) = history.txs.iter().find(|t| t.txid == txid) {
                scan.add_tx(txid, anchor(tx_seen)?);
            }
        }
        Ok(())
    }

    /// A script with an address having `tx` in its history: the one of an output, or of an output it
    /// spends. `None` if the server doesn't know a transaction it spends, and so neither `tx`.
    fn indexed_spk(&self, tx: &Transaction) -> Result<Option<ScriptBuf>, Error> {
        let has_address = |spk: &ScriptBuf| self.address(spk).is_ok();
        let mut outputs = tx.output.iter().map(|o| &o.script_pubkey);
        if let Some(spk) = outputs.find(|spk| has_address(spk)) {
            return Ok(Some(spk.clone()));
        }
        for input in tx.input.iter().filter(|_| !tx.is_coinbase()) {
            let outpoint = input.previous_output;
            let Some(previous) = self.fetch_tx(outpoint.txid)? else {
                return Ok(None);
            };
            let output = previous.output.get(outpoint.vout as usize).cloned();
            if let Some(output) = output.filter(|o| has_address(&o.script_pubkey)) {
                return Ok(Some(output.script_pubkey));
            }
        }
        let spk = tx.output.first().map(|o| o.script_pubkey.clone());
        Err(Error::NonAddressScript(spk.unwrap_or_default()))
    }

    /// Add to `scan` the transactions with the given outputs and the ones spending them.
    ///
    /// Returns the transactions of the `OP_RETURN` outputs, which are not added: these outputs
    /// can't be spent and have no address.
    fn scan_outpoints(
        &self,
        outpoints: BTreeSet<OutPoint>,
        parallel_requests: usize,
        scan: &mut Scan,
    ) -> Result<Vec<Txid>, Error> {
        let outpoints: Vec<_> = outpoints.into_iter().collect();
        let txs = parallel(&outpoints, parallel_requests, |o| self.fetch_tx(o.txid))?;
        let (unspendable, spendable): (Vec<_>, Vec<_>) = outpoints
            .into_iter()
            .zip(txs)
            .filter_map(|(outpoint, tx)| {
                let output = tx?.output.get(outpoint.vout as usize)?.clone();
                Some((outpoint, output.script_pubkey))
            })
            .partition(|(_, spk)| spk.is_op_return());
        let (outpoints, spks): (Vec<_>, Vec<_>) = spendable.into_iter().unzip();
        let histories = self.histories(&spks, parallel_requests, &mut scan.tips)?;
        for (outpoint, history) in outpoints.into_iter().zip(histories) {
            let txs = parallel(&history.txs, parallel_requests, |t| self.fetch_tx(t.txid))?;
            for (tx_seen, tx) in history.txs.iter().zip(txs) {
                if tx.is_none() && tx_seen.height > 0 {
                    // it may be the one spending the output
                    return Err(Error::MissingTx(tx_seen.txid));
                }
                let relevant = tx_seen.txid == outpoint.txid
                    || tx.is_some_and(|tx| tx.input.iter().any(|i| i.previous_output == outpoint));
                if relevant {
                    scan.add_tx(tx_seen.txid, anchor(tx_seen)?);
                }
            }
        }
        Ok(unspendable.into_iter().map(|(o, _)| o.txid).collect())
    }

    fn address(&self, spk: &ScriptBuf) -> Result<Address, Error> {
        Address::from_script(spk, self.network).map_err(|_| Error::NonAddressScript(spk.clone()))
    }

    /// The whole history of each script. The ones given more than once are requested once.
    fn histories(
        &self,
        spks: &[ScriptBuf],
        parallel_requests: usize,
        tips: &mut Tips,
    ) -> Result<Vec<History>, Error> {
        let mut addresses = vec![];
        let mut positions = HashMap::new();
        for spk in spks {
            if !positions.contains_key(spk) {
                positions.insert(spk, addresses.len());
                addresses.push(self.address(spk)?);
            }
        }
        let batches: Vec<_> = addresses.chunks(self.batch_size).collect();
        let pages = parallel(&batches, parallel_requests, |batch| {
            api::addresses(&self.inner, batch, 0)
        })?;

        let mut histories = Vec::with_capacity(addresses.len());
        let mut truncated = vec![];
        for (batch, page) in batches.into_iter().zip(pages) {
            for (address, txs) in batch.iter().zip(page.histories) {
                if !page.has_more.is_empty() && page.has_more.contains(&address.to_string()) {
                    truncated.push((histories.len(), address));
                }
                histories.push(History {
                    txs: Arc::new(txs),
                    lossy: false,
                });
            }
            tips.add(page.tip)?;
        }

        let complete = parallel(&truncated, parallel_requests, |(_, address)| {
            self.paged_history(address)
        })?;
        for ((i, _), (history, page_tip)) in truncated.into_iter().zip(complete) {
            histories[i] = history;
            tips.add(page_tip)?;
        }
        Ok(spks
            .iter()
            .map(|spk| histories[positions[spk]].clone())
            .collect())
    }

    /// The whole history of an address having more than a page of it.
    ///
    /// A new block moves the entries among the pages, so all of them must have the same tip.
    fn paged_history(&self, address: &Address) -> Result<(History, BlockMeta), Error> {
        let addresses = std::slice::from_ref(address);
        'attempt: for attempt in 0..PAGING_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(PAGING_BACKOFF * 2u32.pow(attempt - 1));
            }
            let mut page = api::addresses(&self.inner, addresses, 0)?;
            let tip = page.tip;
            let mut txs = page.histories.remove(0);
            let mut known: HashSet<Txid> = txs.iter().map(|t| t.txid).collect();
            let mut lossy = false;
            let mut number = 0u16;
            while !page.has_more.is_empty() {
                lossy |= txs.iter().any(|t| t.height == 0);
                number = number.checked_add(1).ok_or_else(|| {
                    Error::InvalidResponse(format!("history of {address} is too long"))
                })?;
                page = api::addresses(&self.inner, addresses, number)?;
                if page.tip != tip {
                    continue 'attempt;
                }
                let mut entries = page.histories.remove(0);
                // pages may overlap if the mempool changes, but one with nothing new and others to
                // follow is of a server that would make this go on for all the possible pages
                let known_before = known.len();
                known.extend(entries.iter().map(|t| t.txid));
                if known.len() == known_before && !page.has_more.is_empty() {
                    return Err(Error::InvalidResponse(format!(
                        "page {number} of the history of {address} has nothing new"
                    )));
                }
                txs.append(&mut entries);
            }
            return Ok((
                History {
                    txs: Arc::new(txs),
                    lossy,
                },
                tip,
            ));
        }
        Err(Error::ChainChanged)
    }

    /// Download what's needed to turn a scan into an update.
    fn finish(
        &self,
        mut scan: Scan,
        start_time: u64,
        local_tip: Option<CheckPoint>,
        parallel_requests: usize,
        fetch_prev_txouts: bool,
    ) -> Result<(TxUpdate<ConfirmationBlockTime>, Option<CheckPoint>), Error> {
        if scan.tips.lowest().is_none() && local_tip.is_some() {
            scan.tips.add(self.get_tip()?)?;
        }
        let mut update = TxUpdate::default();
        let seen: Vec<_> = scan.seen.iter().collect();
        let txs = parallel(&seen, parallel_requests, |(txid, _)| self.fetch_tx(**txid))?;
        // also the ones made during the scan
        let broadcasts: Vec<_> = self
            .broadcasts
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, _)| scan.started.saturating_duration_since(*at) < BROADCAST_GRACE)
            .map(|(_, tx)| tx.clone())
            .collect();
        let confirmed = seen.iter().filter(|(_, anchor)| anchor.is_some());
        let confirmed = confirmed.map(|(txid, _)| **txid).collect();
        let MempoolChanges { sent, replaced } =
            mempool_changes(&broadcasts, &self.tx_cache.lock().unwrap(), &confirmed);
        for ((&txid, &anchor), tx) in seen.into_iter().zip(txs) {
            match (tx, anchor) {
                (Some(tx), Some(anchor)) => {
                    update.txs.push(tx);
                    update.anchors.insert((anchor, txid));
                }
                // seen now, it would prevail for BDK over the one that replaces it
                (Some(_), None) if replaced.contains(&txid) => {}
                // reported as seen below
                (Some(tx), None) => update.txs.push(tx),
                (None, Some(_)) => return Err(Error::MissingTx(txid)),
                // it has just left the mempool
                (None, None) => {}
            }
        }
        // a transaction can be missing for a script and seen for another, if it enters or leaves the
        // mempool meanwhile: it's kept, if it has left the next sync finds out
        update.evicted_ats = scan
            .missing
            .into_iter()
            .filter(|txid| !scan.seen.contains_key(txid) && !sent.contains(txid))
            .map(|txid| (txid, start_time))
            .collect();
        if fetch_prev_txouts {
            self.insert_prev_txouts(&mut update, parallel_requests)?;
        }

        let chain_update = self.chain_update(&scan.tips, local_tip, &update)?;

        // A transaction may be in a block that isn't in the update of the chain, for example if it
        // has been confirmed during the scan. For BDK it's not confirmed yet: report it as seen, or
        // a past eviction or a conflict could prevail.
        let lowest = scan.tips.lowest().map_or(0, |tip| tip.height);
        let blocks: Option<HashSet<BlockId>> = chain_update
            .as_ref()
            .map(|chain| chain.iter().map(|c| c.block_id()).collect());
        let confirmed: HashSet<Txid> = update
            .anchors
            .iter()
            .filter(|(anchor, _)| match &blocks {
                Some(blocks) => blocks.contains(&anchor.block_id),
                None => anchor.block_id.height <= lowest,
            })
            .map(|(_, txid)| *txid)
            .collect();
        for tx in update.txs.iter().filter(|tx| !tx.is_coinbase()) {
            let txid = tx.compute_txid();
            if !confirmed.contains(&txid) {
                update.seen_ats.insert((txid, start_time));
            }
        }
        Ok((update, chain_update))
    }

    fn insert_prev_txouts(
        &self,
        update: &mut TxUpdate<ConfirmationBlockTime>,
        parallel_requests: usize,
    ) -> Result<(), Error> {
        let mut outpoints: BTreeMap<Txid, BTreeSet<u32>> = BTreeMap::new();
        for tx in update.txs.iter().filter(|tx| !tx.is_coinbase()) {
            for input in &tx.input {
                let outpoint = input.previous_output;
                outpoints
                    .entry(outpoint.txid)
                    .or_default()
                    .insert(outpoint.vout);
            }
        }
        for tx in &update.txs {
            outpoints.remove(&tx.compute_txid());
        }
        let outpoints: Vec<_> = outpoints.into_iter().collect();
        let txs = parallel(&outpoints, parallel_requests, |(txid, _)| {
            self.fetch_tx(*txid)?.ok_or(Error::MissingTx(*txid))
        })?;
        for ((txid, vouts), tx) in outpoints.into_iter().zip(txs) {
            for vout in vouts {
                let output = tx.output.get(vout as usize).ok_or_else(|| {
                    Error::InvalidResponse(format!("spent output {txid}:{vout} doesn't exist"))
                })?;
                update
                    .txouts
                    .insert(OutPoint::new(txid, vout), output.clone());
            }
        }
        Ok(())
    }

    /// The update of the local chain up to the tip of the scan, with a checkpoint for each anchor.
    ///
    /// If the server is behind the local chain, and they don't conflict, the local tip is kept.
    fn chain_update(
        &self,
        tips: &Tips,
        local_tip: Option<CheckPoint>,
        update: &TxUpdate<ConfirmationBlockTime>,
    ) -> Result<Option<CheckPoint>, Error> {
        let Some(remote_tip) = tips.lowest() else {
            return Ok(None);
        };
        let mut conflict = false;
        let mut looked_up = false;

        let chain_update = match local_tip {
            Some(local_tip) => {
                let mut blocks: BTreeMap<u32, BlockHash> = update
                    .anchors
                    .iter()
                    .map(|(anchor, _)| (anchor.block_id.height, anchor.block_id.hash))
                    .filter(|(height, _)| *height < remote_tip.height)
                    .collect();
                blocks.insert(remote_tip.height, remote_tip.hash);

                let mut agreement = None;
                let mut last_checked = local_tip.hash();
                for local in local_tip.iter() {
                    if local.height() > remote_tip.height {
                        continue;
                    }
                    let remote = match blocks.get(&local.height()) {
                        Some(hash) => *hash,
                        None => {
                            looked_up = true;
                            api::block_hash(&self.inner, local.height())?
                                .ok_or(Error::ChainChanged)?
                        }
                    };
                    if remote == local.hash() {
                        agreement = Some(local);
                        break;
                    }
                    // include the conflicting heights, to have the local blocks replaced
                    blocks.insert(local.height(), remote);
                    conflict = true;
                    last_checked = local.hash();
                }
                let mut chain = agreement.ok_or(Error::NoPointOfAgreement(last_checked))?;
                if local_tip.height() > remote_tip.height && !conflict {
                    // BDK can't connect an update ending between two local checkpoints, and it's
                    // not known whether the blocks after the agreement are in the local chain
                    blocks.retain(|height, _| *height <= chain.height());
                    chain = local_tip;
                }
                let present: HashSet<u32> = chain.iter().map(|c| c.height()).collect();
                for (height, hash) in blocks {
                    if !present.contains(&height) {
                        chain = chain.insert(BlockId { height, hash });
                    }
                }
                Some(chain)
            }
            None => None,
        };

        // the data comes from several responses: if the chain has changed meanwhile, it's
        // consistent only if all of their tips are in the same chain
        if conflict || looked_up || tips.0.len() > 1 {
            for (height, hash) in &tips.0 {
                if api::block_hash(&self.inner, *height)? != Some(*hash) {
                    return Err(Error::ChainChanged);
                }
            }
        }
        Ok(chain_update)
    }

    /// Get the hash, the timestamp and the height of the chain tip.
    pub fn get_tip(&self) -> Result<BlockMeta, Error> {
        // only the waterfalls endpoint returns the height with the hash: any address will do
        let unused = ScriptBuf::new_p2wsh(&WScriptHash::all_zeros());
        Ok(api::addresses(&self.inner, &[self.address(&unused)?], 0)?.tip)
    }
}

/// Where a transaction is confirmed, `None` if it's in the mempool.
fn anchor(tx_seen: &TxSeen) -> Result<Option<ConfirmationBlockTime>, Error> {
    if tx_seen.height == 0 {
        return Ok(None);
    }
    match (tx_seen.block_hash, tx_seen.block_timestamp) {
        (Some(hash), Some(timestamp)) => Ok(Some(ConfirmationBlockTime {
            block_id: BlockId {
                height: tx_seen.height,
                hash,
            },
            confirmation_time: timestamp.into(),
        })),
        _ => Err(Error::InvalidResponse(format!(
            "no block for confirmed transaction {}",
            tx_seen.txid
        ))),
    }
}

fn tx_status(anchor: Option<ConfirmationBlockTime>) -> TxStatus {
    TxStatus {
        confirmed: anchor.is_some(),
        block_height: anchor.map(|a| a.block_id.height),
        block_hash: anchor.map(|a| a.block_id.hash),
        block_time: anchor.map(|a| a.confirmation_time),
    }
}

/// Map `items` with at most `threads` threads, keeping the order and stopping at the first error.
fn parallel<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> Result<R, Error> + Sync,
) -> Result<Vec<R>, Error> {
    let threads = threads.max(1);
    if threads == 1 || items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let results = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|scope| {
        for _ in 0..threads.min(items.len()) {
            scope.spawn(|| {
                use std::sync::atomic::Ordering::Relaxed;
                while !failed.load(Relaxed) {
                    let i = next.fetch_add(1, Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = f(item);
                    if result.is_err() {
                        failed.store(true, Relaxed);
                    }
                    results.lock().unwrap().push((i, result));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}
