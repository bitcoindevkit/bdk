//! Verification of unconfirmed transactions that spend outputs we own.
//!
//! Unconfirmed transactions come from chain sources which may not be trusted (Electrum, Esplora,
//! ...). A malicious source can withhold a transaction we broadcast and return a conflicting one
//! instead, with invalid signatures and outputs paying an attacker. If the user then fee-bumps the
//! forged transaction, they sign a *valid* transaction paying the attacker.
//!
//! The methods here refuse such transactions by checking the inputs that spend our own outputs.
//! These are the only inputs we can always check (we know their prevouts), and the only ones we
//! would ever sign for in a replacement. Only public data is needed, so this works for watch-only
//! wallets.

use core::fmt;

use alloc::sync::Arc;
use alloc::vec::Vec;
use bitcoin::{
    secp256k1::{Secp256k1, Verification},
    sighash::Prevouts,
    OutPoint, Transaction, TxOut, Txid,
};
use miniscript::interpreter::Interpreter;

use crate::{
    collections::{BTreeMap, HashMap, HashSet},
    indexed_tx_graph::{ChangeSet, IndexedTxGraph},
    local_chain::LocalChain,
    tx_graph::TxUpdate,
    Anchor, Indexer, Merge,
};

/// Why a transaction was rejected, see [`RejectedTx`].
///
/// Only the first owned input that failed verification is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TxRejectedReason {
    /// An owned input does not validly satisfy its prevout script: its signatures (or other
    /// satisfactions) are missing or invalid.
    ///
    /// The chain source that returned the transaction is likely malicious.
    InvalidInput {
        /// Index of the offending input.
        input_index: usize,
    },
    /// An owned taproot input fails to verify, and the prevouts of some other inputs are unknown.
    ///
    /// Taproot signatures (other than `SIGHASH_ANYONECANPAY` ones) commit to the prevouts of all
    /// the inputs, so the input may be validly signed but can't be verified. This is expected for
    /// legitimate payjoins or coinjoins synced without their foreign prevouts, but a forged
    /// transaction can be reported the same way.
    MissingPrevouts {
        /// Index of the input that could not be verified.
        input_index: usize,
    },
}

impl fmt::Display for TxRejectedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput { input_index } => write!(
                f,
                "input {input_index} spends an owned output without a valid satisfaction"
            ),
            Self::MissingPrevouts { input_index } => write!(
                f,
                "input {input_index} spends an owned taproot output and can't be verified without the missing prevouts"
            ),
        }
    }
}

impl core::error::Error for TxRejectedReason {}

/// An unconfirmed transaction that was not applied because the inputs spending our own outputs
/// could not be verified.
///
/// Rejections are not persisted: a chain source that keeps returning the transaction causes it to
/// be rejected again every time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RejectedTx {
    /// Transaction id.
    pub txid: Txid,
    /// The rejected transaction.
    pub tx: Arc<Transaction>,
    /// Why the transaction was rejected.
    pub reason: TxRejectedReason,
}

impl<A: Anchor, I: Indexer> IndexedTxGraph<A, I> {
    /// Verifies the inputs of `tx` that spend outputs we own, i.e. outputs for which
    /// [`Indexer::is_spk_relevant`] is true.
    ///
    /// Prevouts are looked up in the graph. Inputs whose prevout is unknown or not owned are not
    /// verified, but an owned input that can't be verified is an error.
    ///
    /// **Always call this before replacing (fee-bumping) a transaction.** The graph can contain
    /// forged transactions even if it is only updated with [`apply_update`]:
    ///
    /// * Confirmed transactions are not verified, and proof of work is not validated. A malicious
    ///   chain source can confirm a forged transaction in a fake block, then reorg it away.
    /// * Forged transactions may have been persisted before verification was in use.
    ///
    /// # Taproot
    ///
    /// Taproot signatures commit to the prevouts of *all* the inputs, unless they use
    /// `SIGHASH_ANYONECANPAY`. If some prevouts are unknown (e.g. the foreign inputs of a payjoin),
    /// this fails with [`TxRejectedReason::MissingPrevouts`]. Insert the missing prevouts with
    /// [`insert_txout`](Self::insert_txout) to make the transaction verifiable.
    ///
    /// [`apply_update`]: Self::apply_update
    pub fn verify_owned_inputs(&self, tx: &Transaction) -> Result<(), TxRejectedReason> {
        self.verify_with(
            &Secp256k1::verification_only(),
            tx,
            &HashMap::new(),
            &BTreeMap::new(),
        )
    }

    /// Like [`verify_owned_inputs`](Self::verify_owned_inputs), additionally looking up prevouts in
    /// `new_txs` and `new_txouts`, which are not in the graph yet.
    fn verify_with<C: Verification>(
        &self,
        secp: &Secp256k1<C>,
        tx: &Transaction,
        new_txs: &HashMap<Txid, Arc<Transaction>>,
        new_txouts: &BTreeMap<OutPoint, TxOut>,
    ) -> Result<(), TxRejectedReason> {
        // Outputs of full transactions are committed to by the txid, whereas floating txouts are
        // only claimed by the chain source. Full transactions must therefore have precedence:
        // otherwise a floating txout with a bogus script could make an owned input look foreign.
        let get_prevout = |op: OutPoint| -> Option<&TxOut> {
            let full_tx_output = match new_txs.get(&op.txid) {
                Some(tx) => tx.output.get(op.vout as usize),
                None => None,
            };
            full_tx_output
                .or_else(|| self.graph().get_txout(op))
                .or_else(|| new_txouts.get(&op))
        };
        let prevouts = tx
            .input
            .iter()
            .map(|txin| get_prevout(txin.previous_output))
            .collect::<Vec<Option<&TxOut>>>();
        let all_prevouts = prevouts.iter().copied().collect::<Option<Vec<&TxOut>>>();

        for (input_index, (txin, prevout)) in tx.input.iter().zip(&prevouts).enumerate() {
            let Some(prevout) = *prevout else { continue };
            if !self.index.is_spk_relevant(&prevout.script_pubkey) {
                continue;
            }

            let interpreter = Interpreter::from_txdata(
                &prevout.script_pubkey,
                &txin.script_sig,
                &txin.witness,
                txin.sequence,
                tx.lock_time,
            )
            .map_err(|_| TxRejectedReason::InvalidInput { input_index })?;

            // Legacy and segwit v0 signatures only need the input's own prevout, as do taproot
            // signatures with `SIGHASH_ANYONECANPAY`. Other taproot signatures need all prevouts,
            // and fail to verify with `Prevouts::One`.
            let interpreter_prevouts = match &all_prevouts {
                Some(all) => Prevouts::All(all.as_slice()),
                None => Prevouts::One(input_index, prevout),
            };

            // The interpreter yields an error if a signature is invalid or if the script ends up
            // dissatisfied, so the input is valid iff no item is an error.
            let is_valid = interpreter
                .iter(secp, tx, input_index, &interpreter_prevouts)
                .all(|res| res.is_ok());
            if !is_valid {
                return Err(
                    if all_prevouts.is_none() && prevout.script_pubkey.is_p2tr() {
                        TxRejectedReason::MissingPrevouts { input_index }
                    } else {
                        TxRejectedReason::InvalidInput { input_index }
                    },
                );
            }
        }

        Ok(())
    }
}

impl<A: Anchor, I: Indexer> IndexedTxGraph<A, I>
where
    I::ChangeSet: Default + Merge,
{
    /// Apply an `update`, rejecting unconfirmed transactions that fail verification.
    ///
    /// Contrary to [`apply_update_unverified`](Self::apply_update_unverified), unconfirmed
    /// transactions spending outputs we own without valid signatures (or other satisfactions)
    /// are dropped from the `update` and returned. Evictions of transactions conflicting with a
    /// dropped transaction are dropped too, so that a forged transaction can't evict the one it
    /// attempts to replace.
    ///
    /// `chain` determines which transactions are confirmed. Transactions anchored in it are not
    /// verified, so that legitimate spends that can't be verified are still accepted once
    /// confirmed. This makes it necessary to also call
    /// [`verify_owned_inputs`](Self::verify_owned_inputs) before replacing a transaction.
    ///
    /// # Before calling
    ///
    /// * Apply the chain update received along with `update` to `chain`. Otherwise, newly confirmed
    ///   transactions are considered unconfirmed.
    /// * Reveal the script pubkeys found by the chain source (e.g. with
    ///   [`KeychainTxOutIndex::reveal_to_target_multi`]). Otherwise, inputs spending from script
    ///   pubkeys that are not indexed yet are not verified.
    ///
    /// # Taproot
    ///
    /// Transactions spending an owned taproot output along with foreign inputs are rejected with
    /// [`TxRejectedReason::MissingPrevouts`] if the foreign prevouts are neither in the graph nor
    /// in the `update`. `bdk_esplora` always provides them. `bdk_electrum` only does when syncing
    /// with `fetch_prev_txouts = true`.
    ///
    /// [`KeychainTxOutIndex::reveal_to_target_multi`]: crate::keychain_txout::KeychainTxOutIndex::reveal_to_target_multi
    pub fn apply_update<D>(
        &mut self,
        chain: &LocalChain<D>,
        mut update: TxUpdate<A>,
    ) -> (ChangeSet<A, I::ChangeSet>, Vec<RejectedTx>) {
        let rejected = self.reject_unverified(chain, &mut update);
        (self.apply_update_unverified(update), rejected)
    }

    /// Batch insert unconfirmed transactions, filtering out those that are irrelevant and rejecting
    /// those that fail verification.
    ///
    /// Contrary to [`batch_insert_relevant_unconfirmed_unverified`], transactions spending outputs
    /// we own without valid signatures (or other satisfactions) are not inserted, and are
    /// returned instead.
    ///
    /// Prevouts are looked up in the graph and in `unconfirmed_txs`. To have a transaction that
    /// spends an owned taproot output along with foreign inputs accepted, first insert the foreign
    /// prevouts with [`insert_txout`](Self::insert_txout).
    ///
    /// [`batch_insert_relevant_unconfirmed_unverified`]: Self::batch_insert_relevant_unconfirmed_unverified
    pub fn batch_insert_relevant_unconfirmed<T: Into<Arc<Transaction>>>(
        &mut self,
        unconfirmed_txs: impl IntoIterator<Item = (T, u64)>,
    ) -> (ChangeSet<A, I::ChangeSet>, Vec<RejectedTx>) {
        let txs = unconfirmed_txs
            .into_iter()
            .map(|(tx, seen_at)| {
                let tx: Arc<Transaction> = tx.into();
                (tx.compute_txid(), tx, seen_at)
            })
            .collect::<Vec<_>>();
        let new_txs = txs
            .iter()
            .map(|(txid, tx, _)| (*txid, tx.clone()))
            .collect::<HashMap<_, _>>();

        let secp = Secp256k1::verification_only();
        let mut accepted = Vec::with_capacity(txs.len());
        let mut accepted_txids = HashSet::new();
        let mut rejected = Vec::new();
        for (txid, tx, seen_at) in txs {
            match self.verify_with(&secp, &tx, &new_txs, &BTreeMap::new()) {
                Ok(()) => {
                    accepted_txids.insert(txid);
                    accepted.push((tx, seen_at));
                }
                Err(reason) => rejected.push(RejectedTx { txid, tx, reason }),
            }
        }
        retain_rejected(&mut rejected, &accepted_txids);

        (
            self.batch_insert_relevant_unconfirmed_unverified(accepted),
            rejected,
        )
    }

    /// Removes from `update` the unconfirmed transactions that fail verification, along with the
    /// evictions of transactions conflicting with them.
    fn reject_unverified<D>(
        &self,
        chain: &LocalChain<D>,
        update: &mut TxUpdate<A>,
    ) -> Vec<RejectedTx> {
        let graph = self.graph();
        let in_chain = |anchor: &A| {
            let block = anchor.anchor_block();
            chain
                .get(block.height)
                .is_some_and(|cp| cp.hash() == block.hash)
        };
        let confirmed_by_update = update
            .anchors
            .iter()
            .filter(|(anchor, _)| in_chain(anchor))
            .map(|(_, txid)| *txid)
            .collect::<HashSet<Txid>>();
        let is_confirmed = |txid: &Txid| {
            confirmed_by_update.contains(txid)
                || graph
                    .all_anchors()
                    .get(txid)
                    .is_some_and(|anchors| anchors.iter().any(in_chain))
        };
        let new_txs = update
            .txs
            .iter()
            .map(|tx| (tx.compute_txid(), tx.clone()))
            .collect::<HashMap<Txid, Arc<Transaction>>>();

        let secp = Secp256k1::verification_only();
        let mut accepted_txids = HashSet::<Txid>::new();
        let mut rejected = Vec::<RejectedTx>::new();

        // A txid doesn't commit to witnesses, so the update may contain multiple copies of a tx,
        // and the graph may contain yet another one. Each copy of the update is verified on its
        // own, whatever the graph has: a valid copy must be applied so that the graph can pick up
        // its witnesses, and an invalid one must not be.
        let mut txs = Vec::with_capacity(update.txs.len());
        for tx in core::mem::take(&mut update.txs) {
            let txid = tx.compute_txid();
            if !is_confirmed(&txid) {
                if let Err(reason) = self.verify_with(&secp, &tx, &new_txs, &update.txouts) {
                    rejected.push(RejectedTx { txid, tx, reason });
                    continue;
                }
            }
            accepted_txids.insert(txid);
            txs.push(tx);
        }
        update.txs = txs;

        // An update can also make a tx that is already in the graph canonical, without including
        // it. Stale anchors matter as well as `seen_ats`, see `ObservedIn::Block`.
        let mentioned_txids = update
            .seen_ats
            .iter()
            .map(|(txid, _)| *txid)
            .chain(update.anchors.iter().map(|(_, txid)| *txid))
            .filter(|txid| !new_txs.contains_key(txid) && !is_confirmed(txid))
            .collect::<HashSet<Txid>>();
        for txid in mentioned_txids {
            let Some(tx) = graph.get_tx(txid) else {
                continue;
            };
            if let Err(reason) = self.verify_with(&secp, &tx, &new_txs, &update.txouts) {
                rejected.push(RejectedTx { txid, tx, reason });
            }
        }

        retain_rejected(&mut rejected, &accepted_txids);
        if rejected.is_empty() {
            return rejected;
        }

        let rejected_txids = rejected.iter().map(|r| r.txid).collect::<HashSet<Txid>>();
        let rejected_spends = rejected
            .iter()
            .flat_map(|r| r.tx.input.iter().map(|txin| txin.previous_output))
            .collect::<HashSet<OutPoint>>();
        let conflicts_with_rejected = |txid: &Txid| {
            new_txs
                .get(txid)
                .cloned()
                .or_else(|| graph.get_tx(*txid))
                .is_some_and(|tx| {
                    tx.input
                        .iter()
                        .any(|txin| rejected_spends.contains(&txin.previous_output))
                })
        };

        update
            .seen_ats
            .retain(|(txid, _)| !rejected_txids.contains(txid));
        update
            .anchors
            .retain(|(_, txid)| !rejected_txids.contains(txid));
        update
            .evicted_ats
            .retain(|(txid, _)| !conflicts_with_rejected(txid));
        rejected
    }
}

/// Keeps one entry per txid, and none for transactions which also have a valid copy.
fn retain_rejected(rejected: &mut Vec<RejectedTx>, accepted_txids: &HashSet<Txid>) {
    let mut reported = HashSet::new();
    rejected.retain(|r| !accepted_txids.contains(&r.txid) && reported.insert(r.txid));
}
