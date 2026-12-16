//! Tests for the verification of transaction inputs.

#![cfg(feature = "miniscript")]

mod common;

use std::sync::Arc;

use bdk_chain::{
    tx_graph::{self, TxUpdate},
    ConfirmationBlockTime, TxGraph, UnverifiedReason, UnverifiedTx,
};
use bitcoin::{
    hashes::{sha256, Hash},
    Amount, OutPoint, ScriptBuf, TapSighashType, Transaction, TxIn, TxOut, Txid, Witness,
};
use common::*;

/// An unspendable taproot internal key, so that `tr()` descriptors using it are spent by script
/// path.
const UNSPENDABLE_KEY: &str = "50929b74c1a04954b78b4b6035e97a5e078a5a0f28ec96d547bfee9ace803ac0";

/// The transactions of the wallet's graph that fail verification, as `(txid, input, reason)`.
fn unverified(wallet: &TestWallet) -> Vec<(Txid, usize, UnverifiedReason)> {
    let mut unverified = wallet
        .graph
        .graph()
        .unverified_txs()
        .map(
            |UnverifiedTx {
                 txid,
                 input_index,
                 reason,
                 ..
             }| (txid, input_index, reason),
        )
        .collect::<Vec<_>>();
    unverified.sort_by_key(|(txid, ..)| *txid);
    unverified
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

/// Signed spends verify, while forged or unsigned spends don't, for every kind of descriptor.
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
            let _ = wallet.graph.insert_tx(bad.clone());
            assert_eq!(
                unverified(&wallet),
                vec![(bad.compute_txid(), 0, UnverifiedReason::Invalid)],
                "{descriptor}: invalid spend must not verify"
            );
        }

        let _ = wallet.graph.insert_tx(tx);
        assert_eq!(
            unverified(&wallet),
            vec![],
            "{descriptor}: valid spend must verify"
        );
    }
}

/// Inputs whose previous output is not in the graph can't be verified, and are not.
#[test]
fn inputs_with_unknown_prevout_are_not_verified() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let (unknown_foreign, _) = foreign_prevout();

    let mut tx = wallet.payment(&[unknown_foreign], Amount::from_sat(40_000));
    tx.output[0].script_pubkey = wallet.spk(0, 0);
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(unverified(&wallet), vec![]);
}

/// Every input whose previous output is in the graph is verified, whoever owns that output.
#[test]
fn inputs_with_known_prevout_are_verified() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    // A foreign output that the graph knows about.
    let known_foreign = wallet.fund(foreign_spk(), Amount::from_sat(50_000), 1);
    let (unknown_foreign, _) = foreign_prevout();

    let mut tx = wallet.payment(&[unknown_foreign, known_foreign], Amount::from_sat(40_000));
    tx.output[0].script_pubkey = wallet.spk(0, 0);
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(
        unverified(&wallet),
        vec![(txid, 1, UnverifiedReason::Invalid)]
    );
}

/// Script pubkeys that have no rules we can check are not verified.
#[test]
fn unknown_script_pubkeys_are_not_verified() {
    for spk in [
        // Pay-to-anchor.
        ScriptBuf::new_p2a(),
        // A witness program of an unknown version.
        ScriptBuf::from_bytes([&[0x52, 0x20][..], &[0x42; 32]].concat()),
        // A bare script that is not miniscript: `OP_ADD OP_5 OP_EQUAL`.
        ScriptBuf::from_bytes(vec![0x93, 0x55, 0x87]),
    ] {
        let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
        let outpoint = wallet.fund(spk.clone(), Amount::from_sat(50_000), 1);
        let tx = wallet.payment(&[outpoint], Amount::from_sat(40_000));
        let _ = wallet.graph.insert_tx(tx);

        assert_eq!(unverified(&wallet), vec![], "{spk}");
    }
}

/// A script that is not miniscript can't be evaluated, but it must still be the script that the
/// script pubkey commits to.
#[test]
fn non_miniscript_script_only_has_its_commitment_checked() {
    // `OP_ADD OP_5 OP_EQUAL`
    let script = ScriptBuf::from_bytes(vec![0x93, 0x55, 0x87]);
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoint = wallet.fund(
        ScriptBuf::new_p2wsh(&script.wscript_hash()),
        Amount::from_sat(50_000),
        1,
    );

    // The inputs don't add up to 5, but the script is not evaluated.
    let mut tx = wallet.payment(&[outpoint], Amount::from_sat(40_000));
    tx.input[0].witness.push([0x01]);
    tx.input[0].witness.push([0x01]);
    tx.input[0].witness.push(script.as_bytes());
    let _ = wallet.graph.insert_tx(tx.clone());
    assert_eq!(unverified(&wallet), vec![]);

    // Another script is not the one committed to.
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    wallet.fund(
        ScriptBuf::new_p2wsh(&script.wscript_hash()),
        Amount::from_sat(50_000),
        1,
    );
    tx.input[0].witness.clear();
    tx.input[0].witness.push([0x51]);
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);
    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Invalid)]
    );
}

/// Coinbase transactions have no previous output to verify.
#[test]
fn coinbase_is_not_verified() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let coinbase = Transaction {
        input: vec![TxIn::default()],
        output: vec![TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: wallet.spk(0, 0),
        }],
        ..wallet.payment(&[], Amount::ZERO)
    };
    assert!(coinbase.is_coinbase());
    let _ = wallet.graph.insert_tx(coinbase);

    assert_eq!(unverified(&wallet), vec![]);
}

/// Every input is verified, and the first that fails is reported.
#[test]
fn reports_first_failing_input() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoints = [
        wallet.fund(wallet.spk(0, 0), Amount::from_sat(50_000), 1),
        wallet.fund(wallet.spk(0, 1), Amount::from_sat(50_000), 1),
    ];
    let mut tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    tx.input[1].witness.clear();
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(
        unverified(&wallet),
        vec![(txid, 1, UnverifiedReason::Invalid)]
    );
}

/// A txid doesn't commit to witnesses. If the graph holds an unsigned copy of a transaction,
/// inserting a signed copy makes it verify.
#[test]
fn signed_copy_replaces_unsigned_copy() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    let txid = tx.compute_txid();
    let unsigned = strip_signatures(&tx);
    assert_eq!(unsigned.compute_txid(), txid);

    let _ = wallet.graph.insert_tx(unsigned);
    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Invalid)]
    );

    let _ = wallet.graph.insert_tx(tx.clone());
    assert_eq!(unverified(&wallet), vec![]);
    assert_eq!(*wallet.graph.graph().get_tx(txid).unwrap(), tx);
}

/// Taproot signatures (other than `SIGHASH_ANYONECANPAY` ones) commit to all the previous
/// outputs: a taproot spend with a foreign input can only be verified once the foreign previous
/// output is known.
#[test]
fn taproot_spend_with_unknown_foreign_prevout() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let (foreign_op, foreign_txout) = foreign_prevout();

    let tx = wallet.payment(&[foreign_op, outpoints[0]], Amount::from_sat(90_000));
    let psbt = wallet.psbt(tx, &[(foreign_op, foreign_txout.clone())]);
    let tx = wallet.sign_psbt(psbt, &[owner_master()]);
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    // The reported input is the wallet's own.
    assert_eq!(
        unverified(&wallet),
        vec![(txid, 1, UnverifiedReason::MissingPrevouts)]
    );

    let _ = wallet.graph.insert_txout(foreign_op, foreign_txout);
    assert_eq!(unverified(&wallet), vec![]);
}

/// A lying chain source can't make a forged taproot spend verify by providing a wrong previous
/// output for a foreign input.
#[test]
fn taproot_spend_with_wrong_foreign_prevout() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let (foreign_op, foreign_txout) = foreign_prevout();

    let tx = wallet.payment(&[foreign_op, outpoints[0]], Amount::from_sat(90_000));
    let psbt = wallet.psbt(tx, &[(foreign_op, foreign_txout.clone())]);
    let tx = wallet.sign_psbt(psbt, &[owner_master()]);
    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let _ = wallet.graph.insert_tx(forged);
    let _ = wallet.graph.insert_txout(
        foreign_op,
        TxOut {
            value: foreign_txout.value * 2,
            ..foreign_txout
        },
    );

    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 1, UnverifiedReason::Invalid)]
    );
}

/// `SIGHASH_ANYONECANPAY` taproot signatures only commit to the input's own previous output: the
/// spend is verified even though the foreign previous output is unknown.
#[test]
fn taproot_anyonecanpay_spend_with_unknown_foreign_prevout() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let (foreign_op, foreign_txout) = foreign_prevout();

    let tx = wallet.payment(&[foreign_op, outpoints[0]], Amount::from_sat(90_000));
    let mut psbt = wallet.psbt(tx, &[(foreign_op, foreign_txout)]);
    psbt.inputs[1].sighash_type = Some(TapSighashType::AllPlusAnyoneCanPay.into());
    let tx = wallet.sign_psbt(psbt, &[owner_master()]);
    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();

    let _ = wallet.graph.insert_tx(tx);
    assert_eq!(unverified(&wallet), vec![]);

    // Tampering with the outputs still invalidates the signature.
    let _ = wallet.graph.insert_tx(forged);
    assert_eq!(
        unverified(&wallet),
        vec![(forged_txid, 1, UnverifiedReason::Invalid)]
    );
}

/// A taproot annex is committed to by signatures: adding one to a signed key path spend
/// invalidates it.
#[test]
fn taproot_key_path_annex_is_committed_to() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let mut tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    tx.input[0].witness.push([0x50]);
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Invalid)]
    );
}

/// BIP-341: the default sighash type is encoded by a 64-byte signature. The same signature with an
/// explicit zero sighash type byte is invalid.
#[test]
fn taproot_key_path_explicit_default_sighash_type_is_invalid() {
    let mut wallet = TestWallet::new(&[&format!("tr({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let mut tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    let mut sig = tx.input[0].witness.nth(0).unwrap().to_vec();
    assert_eq!(sig.len(), 64);
    sig.push(0x00);
    tx.input[0].witness = Witness::from_slice(&[sig]);
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Invalid)]
    );
}

/// A script path spend with an annex can't be evaluated, so it is not verified.
#[test]
fn taproot_script_path_annex_is_unsupported() {
    let descriptor = format!("tr({UNSPENDABLE_KEY},pk({}))", owner_key(0));
    let mut wallet = TestWallet::new(&[&descriptor]);
    let outpoints = wallet.fund_keychains();
    let mut tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    tx.input[0].witness.push([0x50]);
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Unsupported)]
    );
}

/// Replacing the witness script of a spend by one that anyone can satisfy doesn't verify: the
/// script is committed to by the script pubkey.
#[test]
fn replaced_witness_script_is_invalid() {
    let mut wallet = TestWallet::new(&[&format!("wsh(pk({}))", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let mut tx = wallet.payment(&outpoints, Amount::from_sat(90_000));
    tx.output[0].script_pubkey = attacker_spk();
    // `OP_TRUE`
    tx.input[0].witness.push(ScriptBuf::from_bytes(vec![0x51]));
    let txid = tx.compute_txid();
    let _ = wallet.graph.insert_tx(tx);

    assert_eq!(
        unverified(&wallet),
        vec![(txid, 0, UnverifiedReason::Invalid)]
    );
}

/// A copy of `tx` with a witness that is smaller than a valid one, and invalid.
fn with_garbage_witness(tx: &Transaction) -> Transaction {
    let mut garbage = tx.clone();
    for txin in &mut garbage.input {
        txin.witness = Witness::from_slice(&[[0x00]]);
    }
    assert_eq!(garbage.compute_txid(), tx.compute_txid());
    garbage
}

/// A txid doesn't commit to witnesses, so a chain source can return a transaction we know with
/// another witness. An invalid witness must not replace a valid one, whichever comes first:
/// the transaction would no longer verify.
#[test]
fn invalid_witness_does_not_replace_valid_witness() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    let txid = tx.compute_txid();
    let garbage = with_garbage_witness(&tx);

    // Valid witness first.
    {
        let mut graph = wallet.graph.clone();
        let _ = graph.insert_tx(tx.clone());
        let changeset = graph.insert_tx(garbage.clone());
        assert!(changeset.tx_graph.txs.is_empty());
        assert_eq!(*graph.graph().get_tx(txid).unwrap(), tx);
    }

    // Invalid witness first.
    {
        let mut graph = wallet.graph.clone();
        let _ = graph.insert_tx(garbage.clone());
        assert_eq!(*graph.graph().get_tx(txid).unwrap(), garbage);
        let changeset = graph.insert_tx(tx.clone());
        assert_eq!(changeset.tx_graph.txs, [Arc::new(tx.clone())].into());
        assert_eq!(*graph.graph().get_tx(txid).unwrap(), tx);
    }
}

/// Telling which witness is valid needs the previous output. The result must not depend on the
/// order in which the transactions of an update, or of a changeset, are applied.
#[test]
fn witness_merge_does_not_depend_on_order_within_batch() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let funding_tx = wallet.graph.graph().get_tx(outpoints[0].txid).unwrap();
    let tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    let txid = tx.compute_txid();
    let garbage = with_garbage_witness(&tx);

    // The funding tx comes last: when the two copies are merged, its output is not known yet.
    let mut update = TxUpdate::<ConfirmationBlockTime>::default();
    update.txs = vec![
        Arc::new(tx.clone()),
        Arc::new(garbage.clone()),
        funding_tx.clone(),
    ];
    let mut graph = TxGraph::default();
    let changeset = graph.apply_update(update);
    assert_eq!(*graph.get_tx(txid).unwrap(), tx);

    // The changeset only holds the copy that the graph ended up with, not the one that was
    // merged first: persistence stores one copy per txid. Restoring from it gives the same graph.
    assert_eq!(
        changeset.txs,
        [Arc::new(tx.clone()), funding_tx.clone()].into()
    );
    let restored = TxGraph::from_changeset(changeset);
    assert_eq!(*restored.get_tx(txid).unwrap(), tx);
    assert_eq!(restored, graph);

    // Whatever the order of the copies in the changeset.
    for txs in [[&tx, &garbage], [&garbage, &tx]] {
        let changeset = tx_graph::ChangeSet {
            txs: txs
                .into_iter()
                .cloned()
                .map(Arc::new)
                .chain([funding_tx.clone()])
                .collect(),
            ..Default::default()
        };
        let restored = TxGraph::<ConfirmationBlockTime>::from_changeset(changeset);
        assert_eq!(*restored.get_tx(txid).unwrap(), tx);
    }
}

/// Without the previous output, witnesses can't be verified and the smaller one is kept.
#[test]
fn witness_merge_without_prevout_keeps_smaller_witness() {
    let mut wallet = TestWallet::new(&[&format!("wpkh({})", owner_key(0))]);
    let outpoints = wallet.fund_keychains();
    let tx = wallet.sign(wallet.payment(&outpoints, Amount::from_sat(90_000)));
    let txid = tx.compute_txid();
    let garbage = with_garbage_witness(&tx);

    let mut graph = TxGraph::<ConfirmationBlockTime>::default();
    let _ = graph.insert_tx(tx);
    let _ = graph.insert_tx(garbage.clone());
    assert_eq!(*graph.get_tx(txid).unwrap(), garbage);
}
