//! Tests for the forged-replacement attack: a malicious chain source hides a transaction we
//! broadcast and returns a conflicting transaction with invalid signatures that pays an attacker,
//! hoping that we replace it (e.g. to bump its fee) with a valid transaction that still pays the
//! attacker.
//!
//! Unconfirmed transactions with an input that fails verification must not be canonical.

#![cfg(feature = "miniscript")]

mod common;

use std::sync::Arc;

use bdk_chain::{
    tx_graph::TxUpdate, BlockId, CanonicalParams, ConfirmationBlockTime, IndexedTxGraph,
    UnverifiedReason,
};
use bitcoin::{
    hashes::{sha256, Hash},
    Amount, BlockHash, OutPoint, ScriptBuf, TapSighashType, Transaction, TxOut, Txid,
};
use common::*;

/// An unspendable taproot internal key, so that `tr()` descriptors using it are spent by script
/// path.
const UNSPENDABLE_KEY: &str = "50929b74c1a04954b78b4b6035e97a5e078a5a0f28ec96d547bfee9ace803ac0";

/// A wallet with a funded `wpkh` keychain, and a signed payment spending its only coin.
fn wallet_and_payment() -> (TestWallet, OutPoint, Transaction) {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoint = wallet.fund_keychains()[0];
    let tx = wallet.sign(wallet.payment(&[outpoint], Amount::from_sat(90_000)));
    (wallet, outpoint, tx)
}

fn is_canonical(wallet: &TestWallet, txid: Txid) -> bool {
    wallet.view().tx(txid).is_some()
}

/// The transactions excluded from the canonical view of the wallet because they failed
/// verification, as `(txid, input, reason)`.
fn unverified(wallet: &TestWallet) -> Vec<(Txid, usize, UnverifiedReason)> {
    wallet
        .view()
        .unverified_txs()
        .iter()
        .map(|unverified| (unverified.txid, unverified.input_index, unverified.reason))
        .collect()
}

/// A foreign previous output that the wallet doesn't know about.
///
/// It is a pay-to-anchor output, which anyone can spend with an empty witness.
fn foreign_prevout() -> (OutPoint, TxOut) {
    (
        OutPoint::new(Hash::hash(b"foreign"), 1),
        TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey: ScriptBuf::new_p2a(),
        },
    )
}

/// The chain source returns a forged conflict that was seen after the transaction we broadcast.
#[test]
fn forged_conflict_is_not_canonical() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);
    assert!(is_canonical(&wallet, txid));

    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(forged, 200)]);

    // The forged tx is stored, but it is not canonical and doesn't displace `tx`.
    assert!(wallet.graph.graph().get_tx(forged_txid).is_some());
    assert!(!is_canonical(&wallet, forged_txid));
    assert!(is_canonical(&wallet, txid));
    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 0, UnverifiedReason::Invalid)]
    );
}

/// The chain source hides the transaction we broadcast (evicts it) and returns a forged conflict
/// instead.
#[test]
fn forged_conflict_with_eviction_is_not_canonical() {
    let (mut wallet, outpoint, tx) = wallet_and_payment();
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);

    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let mut update = TxUpdate::default();
    update.txs = vec![Arc::new(forged)];
    update.seen_ats = [(forged_txid, 200)].into();
    update.evicted_ats = [(txid, 200)].into();
    let _ = wallet.graph.apply_update(update);

    assert!(!is_canonical(&wallet, forged_txid));
    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 0, UnverifiedReason::Invalid)]
    );
    // The chain source can still make `tx` look evicted. Our coin then looks unspent, and is not
    // spent by a transaction that pays the attacker.
    assert!(!is_canonical(&wallet, txid));
    assert_eq!(wallet.unspent(), vec![outpoint]);
}

/// A forged transaction may already be persisted by a version that didn't verify transactions.
#[test]
fn forged_tx_loaded_from_changeset_is_not_canonical() {
    let (mut wallet, outpoint, tx) = wallet_and_payment();
    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();

    let mut changeset = wallet.graph.initial_changeset();
    changeset.tx_graph.txs.insert(Arc::new(forged));
    changeset.tx_graph.last_seen.insert(forged_txid, 200);
    let index = wallet.graph.index.clone();
    let (graph, _) =
        IndexedTxGraph::from_changeset(changeset, |_| Ok::<_, core::convert::Infallible>(index))
            .unwrap();
    wallet.graph = graph;

    assert!(!is_canonical(&wallet, forged_txid));
    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 0, UnverifiedReason::Invalid)]
    );
    assert_eq!(wallet.unspent(), vec![outpoint]);
}

/// A txid doesn't commit to witnesses: if the graph holds an unsigned copy of a transaction, it
/// becomes canonical once a signed copy with the same txid is applied.
#[test]
fn signed_copy_in_update_replaces_unsigned_copy_in_graph() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let txid = tx.compute_txid();
    let unsigned = strip_signatures(&tx);
    assert_eq!(unsigned.compute_txid(), txid);

    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(unsigned, 100)]);
    assert!(!is_canonical(&wallet, txid));
    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Invalid)]
    );

    let mut update = TxUpdate::default();
    update.txs = vec![Arc::new(tx.clone())];
    update.seen_ats = [(txid, 200)].into();
    let _ = wallet.graph.apply_update(update);

    assert_eq!(unverified(&wallet), vec![]);
    assert!(is_canonical(&wallet, txid));
    assert_eq!(*wallet.graph.graph().get_tx(txid).unwrap(), tx);
}

/// Inputs whose previous output is unknown can't be verified: an incoming payment with such an
/// input is canonical, whatever its witness.
#[test]
fn received_payment_with_unknown_prevout_is_not_verified() {
    let (mut wallet, _, _) = wallet_and_payment();
    let (foreign_op, _) = foreign_prevout();
    let mut tx = wallet.payment(&[foreign_op], Amount::from_sat(10_000));
    tx.output[0].script_pubkey = wallet.spk(0, 1);
    let txid = tx.compute_txid();
    let _ = wallet.graph.batch_insert_relevant_unconfirmed([(tx, 100)]);

    assert_eq!(unverified(&wallet), vec![]);
    assert!(is_canonical(&wallet, txid));
}

/// Signed spends are canonical, while forged or unsigned spends are not, for every kind of
/// descriptor (including taproot key and script path spends, and timelocked scripts).
#[test]
fn verification_covers_descriptor_types() {
    let key = owner_key(0);
    let other = other_key(0);
    let preimage = [0x42; 32];
    let hash = sha256::Hash::hash(&preimage);
    for descriptor in [
        format!("pkh({key})"),
        format!("wpkh({key})"),
        format!("sh(wpkh({key}))"),
        format!("wsh(multi(1,{key},{other}))"),
        format!("sh(wsh(and_v(v:pk({key}),sha256({hash}))))"),
        format!("wsh(and_v(v:pk({key}),older(6)))"),
        format!("wsh(and_v(v:pk({key}),after(50)))"),
        format!("tr({key})"),
        format!("tr({UNSPENDABLE_KEY},pk({key}))"),
        format!("tr({UNSPENDABLE_KEY},{{pk({other}),and_v(v:pk({key}),older(6))}})"),
    ] {
        let mut wallet = TestWallet::new(&[&descriptor]);
        let outpoints = wallet.fund_keychains();
        let mut tx = wallet.payment(&outpoints, Amount::from_sat(90_000));
        // Satisfy the timelocks, for the descriptors that have one.
        tx.input[0].sequence = bitcoin::Sequence::from_height(6);
        tx.lock_time = bitcoin::absolute::LockTime::from_height(50).unwrap();
        let mut psbt = wallet.psbt(tx, &[]);
        psbt.inputs[0]
            .sha256_preimages
            .insert(hash, preimage.to_vec());
        let tx = wallet.sign_psbt(psbt, &[owner_master()]);

        for bad in [forge(&tx), strip_signatures(&tx)] {
            let mut wallet = TestWallet::new(&[&descriptor]);
            wallet.fund_keychains();
            let bad_txid = bad.compute_txid();
            let _ = wallet.graph.batch_insert_relevant_unconfirmed([(bad, 100)]);
            assert_eq!(
                unverified(&wallet),
                vec![(bad_txid, 0, UnverifiedReason::Invalid)],
                "{descriptor}: invalid spend must be reported"
            );
            assert!(
                !is_canonical(&wallet, bad_txid),
                "{descriptor}: invalid spend must not be canonical"
            );
        }

        let txid = tx.compute_txid();
        let _ = wallet.graph.batch_insert_relevant_unconfirmed([(tx, 100)]);
        assert_eq!(unverified(&wallet), vec![], "{descriptor}");
        assert!(
            is_canonical(&wallet, txid),
            "{descriptor}: valid spend must be canonical"
        );
    }
}

/// Taproot signatures (other than `SIGHASH_ANYONECANPAY` ones) commit to all the previous
/// outputs: a taproot spend with a foreign input can only be verified, and be canonical, once the
/// foreign previous output is known.
#[test]
fn taproot_spend_with_unknown_foreign_prevout() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let (foreign_op, foreign_txout) = foreign_prevout();

    let tx = wallet.payment(&[foreign_op, outpoints[0]], Amount::from_sat(90_000));
    let psbt = wallet.psbt(tx, &[(foreign_op, foreign_txout.clone())]);
    let tx = wallet.sign_psbt(psbt, &[owner_master()]);
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);

    // The foreign prevout is unknown, so our taproot signature can't be verified. The tx is not
    // canonical rather than canonical and unverified. The reported input is our own.
    assert_eq!(
        unverified(&wallet),
        vec![(txid, 1, UnverifiedReason::MissingPrevouts)]
    );
    assert!(!is_canonical(&wallet, txid));

    // The chain source provides the foreign prevout: the tx verifies.
    let mut update = TxUpdate::default();
    update.txs = vec![Arc::new(tx)];
    update.txouts = [(foreign_op, foreign_txout)].into();
    update.seen_ats = [(txid, 100)].into();
    let _ = wallet.graph.apply_update(update);

    assert_eq!(unverified(&wallet), vec![]);
    assert!(is_canonical(&wallet, txid));
}

/// `SIGHASH_ANYONECANPAY` taproot signatures only commit to the input's own previous output: a
/// taproot spend with a foreign input is verified, and canonical, even though the foreign previous
/// output is unknown.
#[test]
fn taproot_anyonecanpay_spend_with_unknown_foreign_prevout() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let (foreign_op, foreign_txout) = foreign_prevout();

    let tx = wallet.payment(&[foreign_op, outpoints[0]], Amount::from_sat(90_000));
    let mut psbt = wallet.psbt(tx, &[(foreign_op, foreign_txout)]);
    psbt.inputs[1].sighash_type = Some(TapSighashType::AllPlusAnyoneCanPay.into());
    let tx = wallet.sign_psbt(psbt, &[owner_master()]);
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);

    assert_eq!(unverified(&wallet), vec![]);
    assert!(is_canonical(&wallet, txid));

    // Tampering with the outputs still invalidates the signature.
    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(forged, 200)]);

    assert!(!is_canonical(&wallet, forged_txid));
    assert!(is_canonical(&wallet, txid));
    assert_eq!(
        unverified(&wallet)
            .into_iter()
            .map(|(txid, ..)| txid)
            .collect::<Vec<_>>(),
        vec![forged_txid]
    );
}

/// Confirmed transactions are not verified, and proof of work is not validated: a malicious chain
/// source can forge a block confirming a forged transaction, then reorg it away. The forged
/// transaction is then unconfirmed, and must not be canonical.
#[test]
fn forged_tx_confirmed_in_fake_block_then_reorged_is_not_canonical() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);

    // The chain source forges a block on top of the tip, confirming the forged conflict.
    let tip = wallet.chain.tip();
    let fake_block = BlockId {
        height: tip.height() + 1,
        hash: BlockHash::hash(b"fake block"),
    };
    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let mut update = TxUpdate::default();
    update.txs = vec![Arc::new(forged)];
    update.anchors = [(
        ConfirmationBlockTime {
            block_id: fake_block,
            confirmation_time: 1_000,
        },
        forged_txid,
    )]
    .into();
    update.seen_ats = [(forged_txid, 200)].into();
    let _ = wallet.graph.apply_update(update);
    wallet
        .chain
        .apply_update(
            tip.clone()
                .push(fake_block.height, fake_block.hash)
                .unwrap(),
        )
        .unwrap();

    // Confirmed transactions are not verified: the forged tx is canonical and replaces `tx`.
    assert_eq!(unverified(&wallet), vec![]);
    assert!(wallet.view().tx(forged_txid).unwrap().pos.is_confirmed());
    assert!(!is_canonical(&wallet, txid));

    // The chain source reorgs the fake block away. The forged tx is unconfirmed again: it is
    // verified, and `tx` is canonical again.
    let real_block = BlockId {
        height: fake_block.height,
        hash: BlockHash::hash(b"real block"),
    };
    wallet
        .chain
        .apply_update(tip.push(real_block.height, real_block.hash).unwrap())
        .unwrap();

    assert!(!is_canonical(&wallet, forged_txid));
    assert!(is_canonical(&wallet, txid));
    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 0, UnverifiedReason::Invalid)]
    );
}

/// Every transaction excluded for failing verification is reported.
#[test]
fn reports_every_unverified_tx() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let forged = forge(&tx);
    let unsigned = strip_signatures(&tx);
    let (forged_txid, unsigned_txid) = (forged.compute_txid(), unsigned.compute_txid());
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(forged, 100)]);
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(unsigned, 100)]);

    let mut reported = unverified(&wallet)
        .into_iter()
        .map(|(txid, ..)| txid)
        .collect::<Vec<_>>();
    reported.sort();
    let mut expected = vec![forged_txid, unsigned_txid];
    expected.sort();
    assert_eq!(reported, expected);
}

/// A forged transaction can't be made canonical by a child that spends it: the child is only
/// "valid" if its parent is.
#[test]
fn forged_parent_of_valid_child_is_not_canonical() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);

    // The forged parent pays the attacker, who validly signs a child that spends it. The parent
    // has no last-seen: it would be canonical as an ancestor of its child. The child pays one of
    // our addresses so that it is relevant.
    let mut attacker = TestWallet::new(&[&format!("wpkh({})", other_key(0))]);
    let mut forged = tx.clone();
    forged.output[0].script_pubkey = attacker.spk(0, 0);
    let forged_txid = forged.compute_txid();
    let _ = attacker.graph.insert_tx(forged.clone());
    let mut child = attacker.payment(&[OutPoint::new(forged_txid, 0)], Amount::from_sat(80_000));
    child.output[0].script_pubkey = wallet.spk(0, 1);
    let child = attacker.sign_psbt(attacker.psbt(child, &[]), &[other_master()]);
    let child_txid = child.compute_txid();
    let _ = wallet.graph.insert_tx(forged);
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(child, 200)]);

    assert!(!is_canonical(&wallet, forged_txid));
    assert!(!is_canonical(&wallet, child_txid));
    assert!(is_canonical(&wallet, txid));
    // Only the transaction that failed verification is reported, not its descendants.
    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 0, UnverifiedReason::Invalid)]
    );
}

/// Every forged ancestor of a transaction is reported, not only one of them.
#[test]
fn every_forged_parent_of_a_child_is_reported() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let mut attacker = TestWallet::new(&[&format!("wpkh({})", other_key(0))]);

    // Two forged spends of two of our coins, both paying the attacker.
    let forged = [0, 1].map(|index| {
        let outpoint = wallet.fund(wallet.spk(0, index), Amount::from_sat(100_000), 1);
        let mut forged = wallet.payment(&[outpoint], Amount::from_sat(90_000));
        forged.output[0].script_pubkey = attacker.spk(0, index);
        let _ = attacker.graph.insert_tx(forged.clone());
        let _ = wallet.graph.insert_tx(forged.clone());
        forged.compute_txid()
    });

    // The attacker validly signs a child that spends both. The forged parents have no last-seen:
    // they are only reached as ancestors of the child.
    let mut child = attacker.payment(
        &forged.map(|txid| OutPoint::new(txid, 0)),
        Amount::from_sat(170_000),
    );
    child.output[0].script_pubkey = wallet.spk(0, 2);
    let child = attacker.sign_psbt(attacker.psbt(child, &[]), &[other_master()]);
    let child_txid = child.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(child, 200)]);

    assert!(!is_canonical(&wallet, child_txid));
    let mut reported = unverified(&wallet);
    reported.sort_by_key(|(txid, ..)| *txid);
    let mut expected = forged.map(|txid| (txid, 0, UnverifiedReason::Invalid));
    expected.sort_by_key(|(txid, ..)| *txid);
    assert_eq!(reported, expected);
    for txid in forged {
        assert!(!is_canonical(&wallet, txid));
    }
}

/// A forged transaction that loses to a conflict for another reason is not reported by the
/// canonical view, but is still listed by the graph.
#[test]
fn forged_tx_that_loses_a_conflict_is_listed_by_the_graph() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let txid = tx.compute_txid();
    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(forged, 100), (tx, 200)]);

    assert!(is_canonical(&wallet, txid));
    assert!(!is_canonical(&wallet, forged_txid));
    assert_eq!(unverified(&wallet), vec![]);
    assert_eq!(
        wallet
            .graph
            .graph()
            .unverified_txs()
            .map(|unverified| unverified.txid)
            .collect::<Vec<_>>(),
        vec![forged_txid]
    );
}

/// Transactions that the caller assumes to be canonical are not verified.
#[test]
fn assumed_canonical_tx_is_not_verified() {
    let (mut wallet, _, tx) = wallet_and_payment();
    let unsigned = strip_signatures(&tx);
    let txid = unsigned.compute_txid();
    let _ = wallet.graph.insert_tx(unsigned);

    let view = wallet.chain.canonical_view(
        wallet.graph.graph(),
        wallet.chain.tip().block_id(),
        CanonicalParams {
            assume_canonical: vec![txid],
        },
    );
    assert!(view.tx(txid).is_some());
    assert!(view.unverified_txs().is_empty());
}

/// Every input whose previous output is known is verified, whoever owns it. An incoming taproot
/// payment that spends an output we know (e.g. the change of a previous payment to us) along with
/// outputs we don't is only canonical once the chain source provides the missing previous outputs.
#[test]
fn incoming_taproot_payment_with_partially_known_prevouts() {
    // The sender has two coins. We know the transaction that created the first one.
    let mut sender = TestWallet::new(&[&format!("tr({})", other_key(0))]);
    let known = sender.fund(sender.spk(0, 0), Amount::from_sat(50_000), 1);
    let unknown = sender.fund(sender.spk(0, 1), Amount::from_sat(50_000), 2);
    let unknown_txout = sender.graph.graph().get_txout(unknown).unwrap().clone();

    let (mut wallet, _, _) = wallet_and_payment();
    let known_tx = sender.graph.graph().get_tx(known.txid).unwrap();
    let _ = wallet.graph.insert_tx(known_tx);

    let mut tx = sender.payment(&[known, unknown], Amount::from_sat(90_000));
    tx.output[0].script_pubkey = wallet.spk(0, 1);
    let tx = sender.sign_psbt(sender.psbt(tx, &[]), &[other_master()]);
    let txid = tx.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100)]);

    assert!(!is_canonical(&wallet, txid));
    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::MissingPrevouts)]
    );

    let mut update = TxUpdate::default();
    update.txouts = [(unknown, unknown_txout)].into();
    let _ = wallet.graph.apply_update(update);

    assert_eq!(unverified(&wallet), vec![]);
    assert!(is_canonical(&wallet, txid));
}
