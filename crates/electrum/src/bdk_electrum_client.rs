use bdk_core::{
    bitcoin::{
        block::Header,
        opcodes::{all::OP_RETURN, OP_FALSE},
        BlockHash, OutPoint, Transaction, Txid,
    },
    collections::{BTreeMap, HashMap, HashSet},
    spk_client::{
        FullScanRequest, FullScanResponse, SpkWithExpectedTxids, SyncRequest, SyncResponse,
    },
    BlockId, CheckPoint, ConfirmationBlockTime, TxUpdate,
};
use electrum_client::{ElectrumApi, Error, HeaderNotification};
use std::convert::TryInto;
use std::sync::{Arc, Mutex};

/// We include a chain suffix of a certain length for the purpose of robustness.
const CHAIN_SUFFIX_LENGTH: u32 = 8;

/// Wrapper around an [`electrum_client::ElectrumApi`] which includes an internal in-memory
/// transaction cache to avoid re-fetching already downloaded transactions.
#[derive(Debug)]
pub struct BdkElectrumClient<E> {
    /// The internal [`electrum_client::ElectrumApi`]
    pub inner: E,
    /// The transaction cache
    tx_cache: Mutex<HashMap<Txid, Arc<Transaction>>>,
    /// The header cache
    block_header_cache: Mutex<HashMap<u32, Header>>,
    /// Cache of transaction anchors
    anchor_cache: Mutex<HashMap<(Txid, BlockHash), ConfirmationBlockTime>>,
}

impl<E: ElectrumApi> BdkElectrumClient<E> {
    /// Creates a new bdk client from a [`electrum_client::ElectrumApi`]
    pub fn new(client: E) -> Self {
        Self {
            inner: client,
            tx_cache: Default::default(),
            block_header_cache: Default::default(),
            anchor_cache: Default::default(),
        }
    }

    /// Insert anchors into the anchor cache so that the client will not re-fetch them.
    ///
    /// Typically used to pre-populate the cache from an existing `TxGraph`.
    pub fn populate_anchor_cache(
        &self,
        tx_anchors: impl IntoIterator<Item = (Txid, impl IntoIterator<Item = ConfirmationBlockTime>)>,
    ) {
        let mut cache = self.anchor_cache.lock().unwrap();
        for (txid, anchors) in tx_anchors {
            for anchor in anchors {
                cache.insert((txid, anchor.block_id.hash), anchor);
            }
        }
    }

    /// Insert transactions into the transaction cache so that the client will not re-fetch them.
    ///
    /// Typically used to pre-populate the cache from an existing `TxGraph`.
    pub fn populate_tx_cache(&self, txs: impl IntoIterator<Item = impl Into<Arc<Transaction>>>) {
        let mut tx_cache = self.tx_cache.lock().unwrap();
        for tx in txs {
            let tx = tx.into();
            let txid = tx.compute_txid();
            tx_cache.insert(txid, tx);
        }
    }

    /// Fetch transaction of given `txid`.
    ///
    /// If it hits the cache it will return the cached version and avoid making the request.
    pub fn fetch_tx(&self, txid: Txid) -> Result<Arc<Transaction>, Error> {
        let tx_cache = self.tx_cache.lock().unwrap();

        if let Some(tx) = tx_cache.get(&txid) {
            return Ok(Arc::clone(tx));
        }

        drop(tx_cache);

        let tx = Arc::new(self.inner.transaction_get(&txid)?);
        let returned_txid = tx.compute_txid();
        if returned_txid != txid {
            return Err(Error::Message(format!(
                "electrum server returned transaction with unexpected txid: expected {txid}, got {returned_txid}"
            )));
        }

        self.tx_cache.lock().unwrap().insert(txid, Arc::clone(&tx));

        Ok(tx)
    }

    /// Broadcasts a transaction to the network.
    ///
    /// This is a re-export of [`ElectrumApi::transaction_broadcast`].
    pub fn transaction_broadcast(&self, tx: &Transaction) -> Result<Txid, Error> {
        self.inner.transaction_broadcast(tx)
    }

    /// Full scan the keychain scripts specified with the blockchain (via an Electrum client) and
    /// returns updates for [`bdk_chain`] data structures.
    ///
    /// - `request`: struct with data required to perform a spk-based blockchain client full scan,
    ///   see [`FullScanRequest`].
    /// - `stop_gap`: the full scan for each keychain stops after a gap of script pubkeys with no
    ///   associated transactions.
    /// - `batch_size`: specifies the max number of script pubkeys to request for in a single batch
    ///   request. A `batch_size` of 0 is treated as 1.
    /// - `fetch_prev_txouts`: specifies whether we want previous `TxOut`s for fee calculation. Note
    ///   that this requires additional calls to the Electrum server, but is necessary for
    ///   calculating the fee on a transaction if your wallet does not own the inputs. Methods like
    ///   [`Wallet.calculate_fee`] and [`Wallet.calculate_fee_rate`] will return a
    ///   [`CalculateFeeError::MissingTxOut`] error if those `TxOut`s are not present in the
    ///   transaction graph.
    ///
    /// [`bdk_chain`]: ../bdk_chain/index.html
    /// [`CalculateFeeError::MissingTxOut`]: ../bdk_chain/tx_graph/enum.CalculateFeeError.html#variant.MissingTxOut
    /// [`Wallet.calculate_fee`]: ../bdk_wallet/struct.Wallet.html#method.calculate_fee
    /// [`Wallet.calculate_fee_rate`]: ../bdk_wallet/struct.Wallet.html#method.calculate_fee_rate
    pub fn full_scan<K: Ord + Clone>(
        &self,
        request: impl Into<FullScanRequest<K>>,
        stop_gap: usize,
        batch_size: usize,
        fetch_prev_txouts: bool,
    ) -> Result<FullScanResponse<K>, Error> {
        let mut request: FullScanRequest<K> = request.into();
        let start_time = request.start_time();

        let tip_and_latest_blocks = match request.chain_tip() {
            Some(chain_tip) => Some(fetch_tip_and_latest_blocks(
                &self.inner,
                chain_tip,
                &mut self.block_header_cache.lock().unwrap(),
            )?),
            None => None,
        };

        let mut tx_update = TxUpdate::<ConfirmationBlockTime>::default();
        let mut last_active_indices = BTreeMap::<K, u32>::default();
        let mut pending_anchors = Vec::new();
        for keychain in request.keychains() {
            let last_revealed = request.last_revealed(&keychain);
            let spks = request
                .iter_spks(keychain.clone())
                .map(|(spk_i, spk)| (spk_i, SpkWithExpectedTxids::from(spk)));
            if let Some(last_active_index) = self.populate_with_spks(
                start_time,
                &mut tx_update,
                spks,
                stop_gap,
                last_revealed,
                batch_size,
                &mut pending_anchors,
            )? {
                last_active_indices.insert(keychain, last_active_index);
            }
        }

        // Fetch previous `TxOut`s for fee calculation if flag is enabled.
        if fetch_prev_txouts {
            self.fetch_prev_txout(&mut tx_update)?;
        }

        if !pending_anchors.is_empty() {
            let anchors = self.batch_fetch_anchors(&pending_anchors)?;
            for (txid, anchor) in anchors {
                tx_update.anchors.insert((anchor, txid));
            }
        }

        let chain_update = match tip_and_latest_blocks {
            Some((chain_tip, latest_blocks)) => Some(chain_update(
                chain_tip,
                &latest_blocks,
                tx_update.anchors.iter().cloned(),
            )?),
            _ => None,
        };

        Ok(FullScanResponse {
            tx_update,
            chain_update,
            last_active_indices,
        })
    }

    /// Sync a set of scripts with the blockchain (via an Electrum client) for the data specified
    /// and returns updates for [`bdk_chain`] data structures.
    ///
    /// - `request`: struct with data required to perform a spk-based blockchain client sync, see
    ///   [`SyncRequest`]
    /// - `batch_size`: specifies the max number of script pubkeys to request for in a single batch
    ///   request. A `batch_size` of 0 is treated as 1.
    /// - `fetch_prev_txouts`: specifies whether we want previous `TxOut`s for fee calculation. Note
    ///   that this requires additional calls to the Electrum server, but is necessary for
    ///   calculating the fee on a transaction if your wallet does not own the inputs. Methods like
    ///   [`Wallet.calculate_fee`] and [`Wallet.calculate_fee_rate`] will return a
    ///   [`CalculateFeeError::MissingTxOut`] error if those `TxOut`s are not present in the
    ///   transaction graph.
    ///
    /// If the scripts to sync are unknown, such as when restoring or importing a keychain that
    /// may include scripts that have been used, use [`full_scan`] with the keychain.
    ///
    /// [`full_scan`]: Self::full_scan
    /// [`bdk_chain`]: ../bdk_chain/index.html
    /// [`CalculateFeeError::MissingTxOut`]: ../bdk_chain/tx_graph/enum.CalculateFeeError.html#variant.MissingTxOut
    /// [`Wallet.calculate_fee`]: ../bdk_wallet/struct.Wallet.html#method.calculate_fee
    /// [`Wallet.calculate_fee_rate`]: ../bdk_wallet/struct.Wallet.html#method.calculate_fee_rate
    pub fn sync<I: 'static>(
        &self,
        request: impl Into<SyncRequest<I>>,
        batch_size: usize,
        fetch_prev_txouts: bool,
    ) -> Result<SyncResponse, Error> {
        let mut request: SyncRequest<I> = request.into();
        let start_time = request.start_time();

        let tip_and_latest_blocks = match request.chain_tip() {
            Some(chain_tip) => Some(fetch_tip_and_latest_blocks(
                &self.inner,
                chain_tip,
                &mut self.block_header_cache.lock().unwrap(),
            )?),
            None => None,
        };

        let mut tx_update = TxUpdate::<ConfirmationBlockTime>::default();
        let mut pending_anchors = Vec::new();
        self.populate_with_spks(
            start_time,
            &mut tx_update,
            request
                .drain_spks_with_expected_txids()
                .enumerate()
                .map(|(i, spk)| (i as u32, spk)),
            usize::MAX,
            None,
            batch_size,
            &mut pending_anchors,
        )?;
        self.populate_with_txids(
            start_time,
            &mut tx_update,
            request.drain_txids(),
            &mut pending_anchors,
        )?;
        self.populate_with_outpoints(
            start_time,
            &mut tx_update,
            request.drain_outpoints(),
            &mut pending_anchors,
        )?;

        // Fetch previous `TxOut`s for fee calculation if flag is enabled.
        if fetch_prev_txouts {
            self.fetch_prev_txout(&mut tx_update)?;
        }

        if !pending_anchors.is_empty() {
            let anchors = self.batch_fetch_anchors(&pending_anchors)?;
            for (txid, anchor) in anchors {
                tx_update.anchors.insert((anchor, txid));
            }
        }

        let chain_update = match tip_and_latest_blocks {
            Some((chain_tip, latest_blocks)) => Some(chain_update(
                chain_tip,
                &latest_blocks,
                tx_update.anchors.iter().cloned(),
            )?),
            None => None,
        };

        Ok(SyncResponse {
            tx_update,
            chain_update,
        })
    }

    /// Populate the `tx_update` with transactions/anchors associated with the given `spks`.
    ///
    /// Transactions that contains an output with requested spk, or spends form an output with
    /// requested spk will be added to `tx_update`. Anchors of the aforementioned transactions are
    /// also included.
    #[allow(clippy::too_many_arguments)]
    fn populate_with_spks(
        &self,
        start_time: u64,
        tx_update: &mut TxUpdate<ConfirmationBlockTime>,
        mut spks_with_expected_txids: impl Iterator<Item = (u32, SpkWithExpectedTxids)>,
        stop_gap: usize,
        last_revealed: Option<u32>,
        batch_size: usize,
        pending_anchors: &mut Vec<(Txid, usize)>,
    ) -> Result<Option<u32>, Error> {
        let mut unused_spk_count = 0_usize;
        let mut last_active_index = Option::<u32>::None;
        let batch_size = batch_size.max(1);

        loop {
            let spks = (0..batch_size)
                .map_while(|_| spks_with_expected_txids.next())
                .collect::<Vec<_>>();
            if spks.is_empty() {
                return Ok(last_active_index);
            }

            let spk_histories = self
                .inner
                .batch_script_get_history(spks.iter().map(|(_, s)| s.spk.as_script()))?;
            check_batch_len("batch_script_get_history", spks.len(), spk_histories.len())?;

            for ((spk_index, spk), spk_history) in spks.into_iter().zip(spk_histories) {
                let beyond_revealed = last_revealed.is_none_or(|lr| spk_index > lr);

                if !spk_history.is_empty() {
                    last_active_index = Some(spk_index);
                    unused_spk_count = 0;
                } else if beyond_revealed {
                    unused_spk_count = unused_spk_count.saturating_add(1);
                    if unused_spk_count >= stop_gap {
                        return Ok(last_active_index);
                    }
                }

                let spk_history_set = spk_history
                    .iter()
                    .map(|res| res.tx_hash)
                    .collect::<HashSet<_>>();

                tx_update.evicted_ats.extend(
                    spk.expected_txids
                        .difference(&spk_history_set)
                        .map(|&txid| (txid, start_time)),
                );

                for tx_res in spk_history {
                    tx_update.txs.push(self.fetch_tx(tx_res.tx_hash)?);
                    match tx_res.height.try_into() {
                        // Returned heights 0 & -1 are reserved for unconfirmed txs.
                        Ok(height) if height > 0 => {
                            pending_anchors.push((tx_res.tx_hash, height));
                        }
                        _ => {
                            tx_update.seen_ats.insert((tx_res.tx_hash, start_time));
                        }
                    }
                }
            }
        }
    }

    /// Populate the `tx_update` with associated transactions/anchors of `outpoints`.
    ///
    /// Transactions in which the outpoint resides, and transactions that spend from the outpoint
    /// are included. Anchors of the aforementioned transactions are included.
    fn populate_with_outpoints(
        &self,
        start_time: u64,
        tx_update: &mut TxUpdate<ConfirmationBlockTime>,
        outpoints: impl IntoIterator<Item = OutPoint>,
        pending_anchors: &mut Vec<(Txid, usize)>,
    ) -> Result<(), Error> {
        // Collect valid outpoints with their corresponding `spk` and `tx`.
        let mut ops_spks_txs = Vec::new();
        for op in outpoints {
            let tx = match self.fetch_tx(op.txid) {
                Ok(tx) => tx,
                Err(electrum_client::Error::Protocol(_)) => continue,
                Err(e) => return Err(e),
            };
            if let Some(txout) = tx.output.get(op.vout as usize) {
                ops_spks_txs.push((op, txout.script_pubkey.clone(), tx));
            }
        }

        // Dedup `spk`s, batch-fetch all histories in one call, and store them in a map.
        let unique_spks: Vec<_> = ops_spks_txs
            .iter()
            .map(|(_, spk, _)| spk.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let histories = self
            .inner
            .batch_script_get_history(unique_spks.iter().map(|spk| spk.as_script()))?;
        check_batch_len(
            "batch_script_get_history",
            unique_spks.len(),
            histories.len(),
        )?;
        let mut spk_map = HashMap::new();
        for (spk, history) in unique_spks.into_iter().zip(histories) {
            spk_map.insert(spk, history);
        }

        for (outpoint, spk, tx) in ops_spks_txs {
            if let Some(spk_history) = spk_map.get(&spk) {
                let mut has_residing = false; // tx in which the outpoint resides

                for res in spk_history {
                    let matched_tx = if !has_residing && res.tx_hash == outpoint.txid {
                        has_residing = true;
                        Arc::clone(&tx)
                    } else if res.tx_hash != outpoint.txid {
                        let res_tx = self.fetch_tx(res.tx_hash)?;
                        // we exclude txs/anchors that do not spend our specified outpoint(s)
                        if !res_tx
                            .input
                            .iter()
                            .any(|txin| txin.previous_output == outpoint)
                        {
                            continue;
                        }
                        res_tx
                    } else {
                        continue;
                    };

                    tx_update.txs.push(matched_tx);
                    match res.height.try_into() {
                        // Returned heights 0 & -1 are reserved for unconfirmed txs.
                        Ok(height) if height > 0 => {
                            pending_anchors.push((res.tx_hash, height));
                        }
                        _ => {
                            tx_update.seen_ats.insert((res.tx_hash, start_time));
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Populate the `tx_update` with transactions/anchors of the provided `txids`.
    fn populate_with_txids(
        &self,
        start_time: u64,
        tx_update: &mut TxUpdate<ConfirmationBlockTime>,
        txids: impl IntoIterator<Item = Txid>,
        pending_anchors: &mut Vec<(Txid, usize)>,
    ) -> Result<(), Error> {
        let mut txs = Vec::<(Txid, Arc<Transaction>)>::new();
        let mut scripts = Vec::new();
        for txid in txids {
            match self.fetch_tx(txid) {
                Ok(tx) => {
                    // pick the first output Electrum will return history for
                    let mut spk = tx.output.iter().find_map(|txo| {
                        let script = &txo.script_pubkey;
                        (!script.is_op_return()
                            && !script
                                .as_bytes()
                                .starts_with(&[OP_FALSE.to_u8(), OP_RETURN.to_u8()]))
                        .then(|| script.clone())
                    });

                    // fallback: if no output is indexable, use the spk of any input's
                    // previous output, its history includes our tx since we spend from it
                    if spk.is_none() && !tx.is_coinbase() {
                        for txin in &tx.input {
                            match self.fetch_tx(txin.previous_output.txid) {
                                Ok(parent) => {
                                    if let Some(prev_out) =
                                        parent.output.get(txin.previous_output.vout as usize)
                                    {
                                        spk = Some(prev_out.script_pubkey.clone());
                                        break;
                                    }
                                }
                                Err(electrum_client::Error::Protocol(_)) => continue,
                                Err(e) => return Err(e),
                            }
                        }
                    }

                    let spk = match spk {
                        Some(spk) => spk,
                        None => continue,
                    };
                    txs.push((txid, tx));
                    scripts.push(spk);
                }
                Err(electrum_client::Error::Protocol(_)) => {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        // because of restrictions of the Electrum API, we have to use the `script_get_history`
        // call to get confirmation status of our transaction
        let spk_histories = self
            .inner
            .batch_script_get_history(scripts.iter().map(|spk| spk.as_script()))?;
        check_batch_len(
            "batch_script_get_history",
            scripts.len(),
            spk_histories.len(),
        )?;

        for (tx, spk_history) in txs.into_iter().zip(spk_histories) {
            if let Some(res) = spk_history.into_iter().find(|res| res.tx_hash == tx.0) {
                match res.height.try_into() {
                    // Returned heights 0 & -1 are reserved for unconfirmed txs.
                    Ok(height) if height > 0 => {
                        pending_anchors.push((tx.0, height));
                    }
                    _ => {
                        tx_update.seen_ats.insert((res.tx_hash, start_time));
                    }
                }
            }

            tx_update.txs.push(tx.1);
        }

        Ok(())
    }

    /// Batch validate Merkle proofs, cache each confirmation anchor, and return them.
    fn batch_fetch_anchors(
        &self,
        txs_with_heights: &[(Txid, usize)],
    ) -> Result<Vec<(Txid, ConfirmationBlockTime)>, Error> {
        let mut results = Vec::with_capacity(txs_with_heights.len());
        let mut to_fetch = Vec::new();

        // Figure out which block heights we need headers for.
        let mut needed_heights: Vec<u32> =
            txs_with_heights.iter().map(|&(_, h)| h as u32).collect();
        needed_heights.sort_unstable();
        needed_heights.dedup();

        let mut height_to_hash = HashMap::with_capacity(needed_heights.len());

        // Collect headers of missing heights, and build `height_to_hash` map.
        {
            let mut cache = self.block_header_cache.lock().unwrap();

            let mut missing_heights = Vec::new();
            for &height in &needed_heights {
                if let Some(header) = cache.get(&height) {
                    height_to_hash.insert(height, header.block_hash());
                } else {
                    missing_heights.push(height);
                }
            }

            if !missing_heights.is_empty() {
                let headers = self.inner.batch_block_header(missing_heights.clone())?;
                check_batch_len("batch_block_header", missing_heights.len(), headers.len())?;
                for (height, header) in missing_heights.into_iter().zip(headers) {
                    height_to_hash.insert(height, header.block_hash());
                    cache.insert(height, header);
                }
            }
        }

        // Check our anchor cache and queue up any proofs we still need.
        {
            let anchor_cache = self.anchor_cache.lock().unwrap();
            for &(txid, height) in txs_with_heights {
                let h = height as u32;
                let hash = height_to_hash[&h];
                if let Some(anchor) = anchor_cache.get(&(txid, hash)) {
                    results.push((txid, *anchor));
                } else {
                    to_fetch.push((txid, height));
                }
            }
        }

        // Fetch merkle proofs.
        let proofs = self.inner.batch_transaction_get_merkle(to_fetch.iter())?;
        check_batch_len("batch_transaction_get_merkle", to_fetch.len(), proofs.len())?;

        // Validate each proof, retrying once for each stale header.
        for ((txid, height), proof) in to_fetch.into_iter().zip(proofs) {
            let mut header = {
                let cache = self.block_header_cache.lock().unwrap();
                cache
                    .get(&(height as u32))
                    .copied()
                    .expect("header already fetched above")
            };
            let mut valid =
                electrum_client::utils::validate_merkle_proof(&txid, &header.merkle_root, &proof);
            if !valid {
                header = self.inner.block_header(height)?;
                self.block_header_cache
                    .lock()
                    .unwrap()
                    .insert(height as u32, header);
                valid = electrum_client::utils::validate_merkle_proof(
                    &txid,
                    &header.merkle_root,
                    &proof,
                );
            }

            // Build and cache the anchor if merkle proof is valid.
            if valid {
                let hash = header.block_hash();
                let anchor = ConfirmationBlockTime {
                    confirmation_time: header.time as u64,
                    block_id: BlockId {
                        height: height as u32,
                        hash,
                    },
                };
                self.anchor_cache
                    .lock()
                    .unwrap()
                    .insert((txid, hash), anchor);
                results.push((txid, anchor));
            }
        }

        Ok(results)
    }

    // Helper function which fetches the `TxOut`s of our relevant transactions' previous
    // transactions, which we do not have by default. This data is needed to calculate the
    // transaction fee.
    fn fetch_prev_txout(
        &self,
        tx_update: &mut TxUpdate<ConfirmationBlockTime>,
    ) -> Result<(), Error> {
        let mut no_dup = HashSet::<Txid>::new();
        for tx in &tx_update.txs {
            if !tx.is_coinbase() && no_dup.insert(tx.compute_txid()) {
                for vin in &tx.input {
                    let outpoint = vin.previous_output;
                    let vout = outpoint.vout;
                    let prev_tx = self.fetch_tx(outpoint.txid)?;
                    // Ensure server returns the expected txout.
                    let txout = prev_tx
                        .output
                        .get(vout as usize)
                        .ok_or_else(|| {
                            electrum_client::Error::Message(format!(
                                "prevout {outpoint} does not exist"
                            ))
                        })?
                        .clone();
                    tx_update.txouts.insert(outpoint, txout);
                }
            }
        }
        Ok(())
    }
}

/// Ensure that a batch response has exactly one entry per request, so that pairing them with
/// `zip` or indexing can never silently drop entries or panic.
fn check_batch_len(method: &str, expected: usize, actual: usize) -> Result<(), Error> {
    if expected != actual {
        return Err(Error::Message(format!(
            "electrum server returned {actual} responses for {expected} {method} requests"
        )));
    }
    Ok(())
}

/// Return a [`CheckPoint`] of the latest tip, that connects with `prev_tip`. The latest blocks are
/// fetched to construct checkpoint updates with the proper [`BlockHash`] in case of re-org.
fn fetch_tip_and_latest_blocks(
    client: &impl ElectrumApi,
    prev_tip: CheckPoint<BlockHash>,
    block_header_cache: &mut HashMap<u32, Header>,
) -> Result<(CheckPoint<BlockHash>, BTreeMap<u32, BlockHash>), Error> {
    let HeaderNotification { height, .. } = client.block_headers_subscribe()?;
    let new_tip_height = u32::try_from(height)
        .map_err(|_| Error::Message(format!("server tip height {height} overflows u32")))?;

    // If electrum returns a tip height that is lower than our previous tip, then checkpoints do
    // not need updating. We just return the previous tip and use that as the point of agreement.
    if new_tip_height < prev_tip.height() {
        return Ok((prev_tip, BTreeMap::new()));
    }

    // Atomically fetch the latest `CHAIN_SUFFIX_LENGTH` count of blocks from Electrum. We use this
    // to construct our checkpoint update.
    let mut new_blocks = {
        let start_height = new_tip_height.saturating_sub(CHAIN_SUFFIX_LENGTH - 1);
        let headers = client
            .block_headers(start_height as _, CHAIN_SUFFIX_LENGTH as _)?
            .headers;
        block_header_cache.extend((start_height..).zip(headers.iter().copied()));

        (start_height..)
            .zip(headers.into_iter().map(|h| h.block_hash()))
            .collect::<BTreeMap<u32, BlockHash>>()
    };

    // Find the "point of agreement" (if any).
    let agreement_cp = {
        let mut agreement_cp = Option::<CheckPoint<BlockHash>>::None;
        for cp in prev_tip.iter() {
            let cp_block = cp.block_id();
            let hash = match new_blocks.get(&cp_block.height) {
                Some(&hash) => hash,
                None => {
                    assert!(
                        new_tip_height >= cp_block.height,
                        "already checked that electrum's tip cannot be smaller"
                    );
                    let header = client.block_header(cp_block.height as _)?;
                    block_header_cache.insert(cp_block.height, header);
                    let hash = header.block_hash();
                    new_blocks.insert(cp_block.height, hash);
                    hash
                }
            };
            if hash == cp_block.hash {
                agreement_cp = Some(cp);
                break;
            }
        }
        agreement_cp
            .ok_or_else(|| Error::Message("cannot find agreement block with server".to_string()))?
    };

    let extension = new_blocks
        .iter()
        .filter({
            let agreement_height = agreement_cp.height();
            move |(height, _)| **height > agreement_height
        })
        .map(|(&height, &hash)| (height, hash));
    let new_tip = agreement_cp
        .extend(extension)
        .expect("extension heights already checked to be greater than agreement height");

    Ok((new_tip, new_blocks))
}

// Add a corresponding checkpoint per anchor height if it does not yet exist. Checkpoints should not
// surpass `latest_blocks`.
fn chain_update(
    mut tip: CheckPoint<BlockHash>,
    latest_blocks: &BTreeMap<u32, BlockHash>,
    anchors: impl Iterator<Item = (ConfirmationBlockTime, Txid)>,
) -> Result<CheckPoint<BlockHash>, Error> {
    for (anchor, _txid) in anchors {
        let height = anchor.block_id.height;

        // Checkpoint uses the `BlockHash` from `latest_blocks` so that the hash will be consistent
        // in case of a re-org.
        if tip.get(height).is_none() && height <= tip.height() {
            let hash = match latest_blocks.get(&height) {
                Some(&hash) => hash,
                None => anchor.block_id.hash,
            };
            tip = tip.insert(height, hash);
        }
    }
    Ok(tip)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(unused_imports)]
mod test {
    use crate::{bdk_electrum_client::TxUpdate, electrum_client::ElectrumApi, BdkElectrumClient};
    use bdk_chain::bitcoin::Amount;
    use bdk_chain::bitcoin::{constants, Network, OutPoint, ScriptBuf, Transaction, TxIn};
    use bdk_chain::CheckPoint;
    use bdk_core::{collections::BTreeMap, spk_client::SyncRequest};
    use bdk_testenv::{anyhow, utils::new_tx, TestEnv};
    use core::time::Duration;
    use electrum_client::Error as ElectrumError;
    use std::sync::Arc;

    #[cfg(feature = "default")]
    #[test]
    fn test_fetch_prev_txout_with_coinbase() {
        let env = TestEnv::new().unwrap();
        let electrum_client =
            electrum_client::Client::new(env.electrsd.electrum_url.as_str()).unwrap();
        let client = BdkElectrumClient::new(electrum_client);

        // Create a coinbase transaction.
        let coinbase_tx = Transaction {
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                ..Default::default()
            }],
            ..new_tx(0)
        };

        assert!(coinbase_tx.is_coinbase());

        // Test that `fetch_prev_txout` does not process coinbase transactions. Calling
        // `fetch_prev_txout` on a coinbase transaction will trigger a `fetch_tx` on a transaction
        // with a txid of all zeros. If `fetch_prev_txout` attempts to fetch this transaction, this
        // assertion will fail.
        let mut tx_update = TxUpdate::default();
        tx_update.txs = vec![Arc::new(coinbase_tx)];
        assert!(client.fetch_prev_txout(&mut tx_update).is_ok());

        // Ensure that the txouts are empty.
        assert_eq!(tx_update.txouts, BTreeMap::default());
    }

    #[cfg(feature = "default")]
    #[test]
    fn test_sync_wrong_network_error() -> anyhow::Result<()> {
        let env = TestEnv::new()?;
        let client = electrum_client::Client::new(env.electrsd.electrum_url.as_str()).unwrap();
        let electrum_client = BdkElectrumClient::new(client);

        let _ = env.mine_blocks(1, None).unwrap();

        let bogus_spks: Vec<ScriptBuf> = Vec::new();
        let bogus_genesis = constants::genesis_block(Network::Testnet).block_hash();
        let bogus_cp = CheckPoint::new(0, bogus_genesis);

        let req = SyncRequest::builder()
            .chain_tip(bogus_cp)
            .spks(bogus_spks)
            .build();
        let err = electrum_client.sync(req, 1, false).unwrap_err();

        assert!(
            matches!(err, ElectrumError::Message(m) if m.contains("cannot find agreement block with server")),
            "expected missing agreement block error"
        );

        Ok(())
    }

    /// This test checks that when a transaction is reorged into a different block
    /// at the same height, `batch_fetch_anchors()` updates its anchor correctly:
    ///
    /// 1. A transaction is confirmed in a block, and that block header is cached.
    /// 2. A reorg happens, replacing that block with a new one at the same height.
    /// 3. When we call `batch_fetch_anchors()`, it should fetch the new block header and recreate
    ///    the transaction’s anchor using the new block hash.
    ///
    /// Reorgs should cause the anchor to point to the new block instead of the stale one.
    #[cfg(feature = "default")]
    #[test]
    fn test_batch_fetch_anchors_reorg_uses_new_hash() -> anyhow::Result<()> {
        let env = TestEnv::new()?;
        let client = electrum_client::Client::new(env.electrsd.electrum_url.as_str()).unwrap();
        let electrum_client = BdkElectrumClient::new(client);

        env.mine_blocks(101, None)?;

        let addr = env
            .rpc_client()
            .get_new_address(None, None)?
            .address()?
            .assume_checked();
        let txid = env.send(&addr, Amount::from_sat(50_000))?;

        // Mine block that confirms transaction.
        env.mine_blocks(1, None)?;
        env.wait_until_electrum_tip_syncs_with_bitcoind(Duration::from_secs(6))?;
        let height: u32 = env.rpc_client().get_block_count()?.into_model().0 as u32;

        // Add the pre-reorg block that the tx is confirmed in to the header cache.
        let header = electrum_client.inner.block_header(height as usize)?;
        {
            electrum_client
                .block_header_cache
                .lock()
                .unwrap()
                .insert(height, header);
        }

        // Reorg to create a new header and hash.
        env.reorg(1)?;
        env.wait_until_electrum_tip_syncs_with_bitcoind(Duration::from_secs(6))?;

        // Calling `batch_fetch_anchors` should fetch new header, replacing the pre-reorg header.
        let anchors = electrum_client.batch_fetch_anchors(&[(txid, height as usize)])?;
        assert_eq!(anchors.len(), 1);

        let new_header = electrum_client.inner.block_header(height as usize)?;
        let new_hash = new_header.block_hash();

        // Anchor should contain new hash.
        let (_, anchor) = anchors[0];
        assert_eq!(anchor.block_id.height, height);
        assert_eq!(anchor.block_id.hash, new_hash);

        // Anchor cache should also contain new hash.
        let cache = electrum_client.anchor_cache.lock().unwrap();
        assert!(cache.get(&(txid, new_hash)).is_some());

        Ok(())
    }

    use bdk_core::bitcoin::{block::Header, consensus::serialize, Script, Txid};
    use bdk_core::collections::HashMap;
    use core::borrow::Borrow;
    use electrum_client::{
        Batch, GetBalanceRes, GetHeadersRes, GetHistoryRes, GetMerkleRes, ListUnspentRes, Param,
        RawHeaderNotification, ScriptStatus, ServerFeaturesRes, TxidFromPosRes,
    };

    struct MockElectrum {
        txs: HashMap<Txid, Transaction>,
        histories: HashMap<ScriptBuf, Vec<GetHistoryRes>>,
        headers: HashMap<u32, Header>,
    }

    impl ElectrumApi for MockElectrum {
        fn raw_call(
            &self,
            _: &str,
            _: impl IntoIterator<Item = Param>,
        ) -> Result<serde_json::Value, ElectrumError> {
            unimplemented!()
        }
        fn batch_call(&self, _: &Batch) -> Result<Vec<serde_json::Value>, ElectrumError> {
            unimplemented!()
        }
        fn block_headers_subscribe_raw(&self) -> Result<RawHeaderNotification, ElectrumError> {
            unimplemented!()
        }
        fn block_headers_pop_raw(&self) -> Result<Option<RawHeaderNotification>, ElectrumError> {
            unimplemented!()
        }
        fn block_header_raw(&self, height: usize) -> Result<Vec<u8>, ElectrumError> {
            let h = u32::try_from(height)
                .map_err(|_| ElectrumError::Message(format!("invalid height {height}")))?;
            self.headers
                .get(&h)
                .map(serialize)
                .ok_or_else(|| ElectrumError::Message(format!("missing header {height}")))
        }
        fn block_headers(&self, _: usize, _: usize) -> Result<GetHeadersRes, ElectrumError> {
            unimplemented!()
        }
        fn estimate_fee(&self, _: usize) -> Result<f64, ElectrumError> {
            unimplemented!()
        }
        fn relay_fee(&self) -> Result<f64, ElectrumError> {
            unimplemented!()
        }
        fn script_subscribe(&self, _: &Script) -> Result<Option<ScriptStatus>, ElectrumError> {
            unimplemented!()
        }
        fn batch_script_subscribe<'s, I>(
            &self,
            _: I,
        ) -> Result<Vec<Option<ScriptStatus>>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<&'s Script>,
        {
            unimplemented!()
        }
        fn script_unsubscribe(&self, _: &Script) -> Result<bool, ElectrumError> {
            unimplemented!()
        }
        fn script_pop(&self, _: &Script) -> Result<Option<ScriptStatus>, ElectrumError> {
            unimplemented!()
        }
        fn script_get_balance(&self, _: &Script) -> Result<GetBalanceRes, ElectrumError> {
            unimplemented!()
        }
        fn batch_script_get_balance<'s, I>(&self, _: I) -> Result<Vec<GetBalanceRes>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<&'s Script>,
        {
            unimplemented!()
        }
        fn script_get_history(&self, _: &Script) -> Result<Vec<GetHistoryRes>, ElectrumError> {
            unimplemented!()
        }
        fn batch_script_get_history<'s, I>(
            &self,
            scripts: I,
        ) -> Result<Vec<Vec<GetHistoryRes>>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<&'s Script>,
        {
            Ok(scripts
                .into_iter()
                .map(|s| self.histories.get(*s.borrow()).cloned().unwrap_or_default())
                .collect())
        }
        fn script_list_unspent(&self, _: &Script) -> Result<Vec<ListUnspentRes>, ElectrumError> {
            unimplemented!()
        }
        fn batch_script_list_unspent<'s, I>(
            &self,
            _: I,
        ) -> Result<Vec<Vec<ListUnspentRes>>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<&'s Script>,
        {
            unimplemented!()
        }
        fn transaction_get_raw(&self, txid: &Txid) -> Result<Vec<u8>, ElectrumError> {
            self.txs
                .get(txid)
                .map(serialize)
                .ok_or_else(|| ElectrumError::Message(format!("missing tx {txid}")))
        }
        fn batch_transaction_get_raw<'t, I>(&self, _: I) -> Result<Vec<Vec<u8>>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<&'t Txid>,
        {
            unimplemented!()
        }
        fn batch_block_header_raw<I>(&self, heights: I) -> Result<Vec<Vec<u8>>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<u32>,
        {
            heights
                .into_iter()
                .map(|h| self.block_header_raw(*h.borrow() as usize))
                .collect()
        }
        fn batch_estimate_fee<I>(&self, _: I) -> Result<Vec<f64>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<usize>,
        {
            unimplemented!()
        }
        fn transaction_broadcast_raw(&self, _: &[u8]) -> Result<Txid, ElectrumError> {
            unimplemented!()
        }
        fn transaction_get_merkle(
            &self,
            _: &Txid,
            _: usize,
        ) -> Result<GetMerkleRes, ElectrumError> {
            unimplemented!()
        }
        fn batch_transaction_get_merkle<I>(
            &self,
            txids_and_heights: I,
        ) -> Result<Vec<GetMerkleRes>, ElectrumError>
        where
            I: IntoIterator + Clone,
            I::Item: Borrow<(Txid, usize)>,
        {
            Ok(txids_and_heights
                .into_iter()
                .map(|item| {
                    let &(_, block_height) = item.borrow();
                    GetMerkleRes {
                        block_height,
                        merkle: Vec::new(),
                        pos: 0,
                    }
                })
                .collect())
        }
        fn txid_from_pos(&self, _: usize, _: usize) -> Result<Txid, ElectrumError> {
            unimplemented!()
        }
        fn txid_from_pos_with_merkle(
            &self,
            _: usize,
            _: usize,
        ) -> Result<TxidFromPosRes, ElectrumError> {
            unimplemented!()
        }
        fn server_features(&self) -> Result<ServerFeaturesRes, ElectrumError> {
            unimplemented!()
        }
        fn ping(&self) -> Result<(), ElectrumError> {
            unimplemented!()
        }
    }

    #[test]
    fn test_populate_with_outpoints_includes_conflicting_spends() {
        use bdk_core::bitcoin::{absolute::LockTime, transaction::Version, TxOut};
        use bdk_core::collections::HashSet;

        let spk = ScriptBuf::new_op_return(b"test-outpoint");
        let funding_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: spk.clone(),
            }],
        };
        let funding_txid = funding_tx.compute_txid();
        let outpoint = OutPoint::new(funding_txid, 0);

        let spend_1 = Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(1),
            input: vec![TxIn {
                previous_output: outpoint,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(9_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let spend_1_txid = spend_1.compute_txid();

        let spend_2 = Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(2),
            input: vec![TxIn {
                previous_output: outpoint,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(8_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let spend_2_txid = spend_2.compute_txid();

        let mut txs = HashMap::new();
        txs.insert(funding_txid, funding_tx);
        txs.insert(spend_1_txid, spend_1);
        txs.insert(spend_2_txid, spend_2);

        let mut histories = HashMap::new();
        histories.insert(
            spk,
            vec![
                GetHistoryRes {
                    height: 0,
                    tx_hash: funding_txid,
                    fee: None,
                },
                GetHistoryRes {
                    height: 0,
                    tx_hash: spend_1_txid,
                    fee: None,
                },
                GetHistoryRes {
                    height: 0,
                    tx_hash: spend_2_txid,
                    fee: None,
                },
            ],
        );

        let client = BdkElectrumClient::new(MockElectrum {
            txs,
            histories,
            headers: HashMap::new(),
        });
        let mut tx_update = TxUpdate::default();
        let mut pending_anchors = Vec::new();
        let start_time = 1_700_000_000;

        client
            .populate_with_outpoints(
                start_time,
                &mut tx_update,
                core::iter::once(outpoint),
                &mut pending_anchors,
            )
            .unwrap();

        let got_txids: HashSet<Txid> = tx_update.txs.iter().map(|tx| tx.compute_txid()).collect();
        assert!(got_txids.contains(&funding_txid));
        assert!(got_txids.contains(&spend_1_txid));
        assert!(got_txids.contains(&spend_2_txid));
        assert!(tx_update.seen_ats.contains(&(funding_txid, start_time)));
        assert!(tx_update.seen_ats.contains(&(spend_1_txid, start_time)));
        assert!(tx_update.seen_ats.contains(&(spend_2_txid, start_time)));
        assert!(pending_anchors.is_empty());
    }

    #[test]
    fn test_sync_outpoints_includes_mixed_confirmation_spends() {
        use bdk_core::bitcoin::{
            absolute::LockTime,
            block::{Header, Version as BlockVersion},
            hashes::Hash,
            transaction::Version,
            BlockHash, CompactTarget, TxMerkleNode, TxOut, Txid,
        };
        use bdk_core::collections::{HashMap, HashSet};
        use bdk_core::{BlockId, ConfirmationBlockTime};
        use electrum_client::GetHistoryRes;

        let spk = ScriptBuf::new_op_return(b"test-mixed-conf-outpoint");
        let funding_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: spk.clone(),
            }],
        };
        let funding_txid = funding_tx.compute_txid();
        let outpoint = OutPoint::new(funding_txid, 0);

        let unconf_spend = Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(1),
            input: vec![TxIn {
                previous_output: outpoint,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(9_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let unconf_spend_txid = unconf_spend.compute_txid();

        let conf_spend = Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(2),
            input: vec![TxIn {
                previous_output: outpoint,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(8_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let conf_spend_txid = conf_spend.compute_txid();

        // An unrelated tx sharing the same spk that does not spend `outpoint`.
        let unrelated_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(3),
            input: vec![TxIn {
                previous_output: OutPoint::new(funding_txid, 1),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(5_000),
                script_pubkey: spk.clone(),
            }],
        };
        let unrelated_txid = unrelated_tx.compute_txid();

        let header_100 = Header {
            version: BlockVersion::ONE,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::from_byte_array(funding_txid.to_byte_array()),
            time: 1_700_000_100,
            bits: CompactTarget::from_consensus(0x207fffff),
            nonce: 0,
        };
        let header_101 = Header {
            version: BlockVersion::ONE,
            prev_blockhash: header_100.block_hash(),
            merkle_root: TxMerkleNode::from_byte_array(conf_spend_txid.to_byte_array()),
            time: 1_700_000_200,
            bits: CompactTarget::from_consensus(0x207fffff),
            nonce: 1,
        };

        let expected_funding_anchor = ConfirmationBlockTime {
            block_id: BlockId {
                height: 100,
                hash: header_100.block_hash(),
            },
            confirmation_time: header_100.time as u64,
        };
        let expected_spend_anchor = ConfirmationBlockTime {
            block_id: BlockId {
                height: 101,
                hash: header_101.block_hash(),
            },
            confirmation_time: header_101.time as u64,
        };

        let funding_entry = GetHistoryRes {
            height: 100,
            tx_hash: funding_txid,
            fee: None,
        };
        let unconf_entry = GetHistoryRes {
            height: 0,
            tx_hash: unconf_spend_txid,
            fee: None,
        };
        let conf_entry = GetHistoryRes {
            height: 101,
            tx_hash: conf_spend_txid,
            fee: None,
        };
        let unrelated_entry = GetHistoryRes {
            height: 0,
            tx_hash: unrelated_txid,
            fee: None,
        };

        let start_time = 1_700_000_000;

        for spend_order in [
            [unconf_entry.clone(), conf_entry.clone()],
            [conf_entry, unconf_entry],
        ] {
            let mut txs = HashMap::new();
            txs.insert(funding_txid, funding_tx.clone());
            txs.insert(unconf_spend_txid, unconf_spend.clone());
            txs.insert(conf_spend_txid, conf_spend.clone());
            txs.insert(unrelated_txid, unrelated_tx.clone());

            let mut headers = HashMap::new();
            headers.insert(100, header_100);
            headers.insert(101, header_101);

            let mut histories = HashMap::new();
            histories.insert(
                spk.clone(),
                vec![
                    funding_entry.clone(),
                    funding_entry.clone(),
                    unrelated_entry.clone(),
                    spend_order[0].clone(),
                    spend_order[1].clone(),
                ],
            );

            let client = BdkElectrumClient::new(MockElectrum {
                txs,
                histories,
                headers,
            });
            let req: SyncRequest<()> = SyncRequest::builder_at(start_time)
                .outpoints([outpoint])
                .build();
            let resp = client.sync(req, 10, false).unwrap();

            let got_txids: HashSet<Txid> = resp
                .tx_update
                .txs
                .iter()
                .map(|tx| tx.compute_txid())
                .collect();
            assert_eq!(
                got_txids,
                HashSet::from([funding_txid, unconf_spend_txid, conf_spend_txid])
            );
            assert!(resp
                .tx_update
                .anchors
                .contains(&(expected_funding_anchor, funding_txid)));
            assert!(resp
                .tx_update
                .anchors
                .contains(&(expected_spend_anchor, conf_spend_txid)));
            assert_eq!(
                resp.tx_update.seen_ats,
                HashSet::from([(unconf_spend_txid, start_time)])
            );
        }
    }
}
