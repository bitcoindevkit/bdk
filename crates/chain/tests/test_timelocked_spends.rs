//! Tests for unconfirmed spends that rely on a timelock.
//!
//! The script interpreter only compares the timelock of a script to the `nSequence` and
//! `nLockTime` fields of the transaction, which anyone who can sign for a timelocked spending path
//! can set. Such a spend must only be canonical if the timelock is met in the chain.

#![cfg(feature = "miniscript")]

mod common;

use bdk_chain::{ConfirmationBlockTime, UnverifiedReason};
use bitcoin::{absolute, Amount, OutPoint, Sequence, Transaction, Txid};
use common::*;

/// The owner can spend at any time. Another party (e.g. the holder of a recovery key) can spend
/// once the coin has 10 confirmations.
fn recovery_descriptor() -> String {
    format!(
        "wsh(or_d(pk({}),and_v(v:pk({}),older(10))))",
        owner_key(0),
        other_key(0)
    )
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

/// A spend of `outpoint` through the recovery path, signed by the other party and paying it.
fn recovery_spend(wallet: &TestWallet, outpoint: OutPoint) -> Transaction {
    let mut tx = wallet.payment(&[outpoint], Amount::from_sat(90_000));
    tx.input[0].sequence = Sequence::from_height(10);
    tx.output[0].script_pubkey = attacker_spk();
    wallet.sign_psbt(wallet.psbt(tx, &[]), &[other_master()])
}

/// The holder of the recovery key runs the chain source. It hides the transaction we broadcast
/// and returns a validly signed spend through the recovery path, before the timelock allows it.
/// If it were canonical, replacing it would pay the recovery key holder.
#[test]
fn premature_recovery_spend_is_not_canonical() {
    let mut wallet = TestWallet::new(&[&recovery_descriptor()]);
    // 6 confirmations at the tip: the recovery path needs 10.
    let outpoint = wallet.fund(
        wallet.spk(0, 0),
        Amount::from_sat(100_000),
        TestWallet::TIP_HEIGHT - 5,
    );
    let tx = wallet.sign(wallet.payment(&[outpoint], Amount::from_sat(90_000)));
    let txid = tx.compute_txid();
    let recovery = recovery_spend(&wallet, outpoint);
    let recovery_txid = recovery.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx, 100), (recovery, 200)]);

    assert!(!is_canonical(&wallet, recovery_txid));
    assert!(is_canonical(&wallet, txid));
    assert_eq!(
        unverified(&wallet),
        vec![(recovery_txid, 0, UnverifiedReason::TimelockNotMet)]
    );
    // The signatures are valid: only the chain tells that the spend is premature.
    assert_eq!(wallet.graph.graph().unverified_txs().count(), 0);
}

/// Once the timelock is met in the next block, the recovery spend can be in a mempool and is
/// canonical.
#[test]
fn mature_recovery_spend_is_canonical() {
    let mut wallet = TestWallet::new(&[&recovery_descriptor()]);
    // Confirmed at height 91, so spendable through the recovery path in block 101.
    let outpoint = wallet.fund(
        wallet.spk(0, 0),
        Amount::from_sat(100_000),
        TestWallet::TIP_HEIGHT - 9,
    );
    let recovery = recovery_spend(&wallet, outpoint);
    let recovery_txid = recovery.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(recovery, 200)]);

    assert_eq!(unverified(&wallet), vec![]);
    assert!(is_canonical(&wallet, recovery_txid));
}

/// A relative timelock can't be met by a coin that is not confirmed.
#[test]
fn relative_timelock_on_unconfirmed_coin_is_not_met() {
    let mut wallet = TestWallet::new(&[
        &format!("wpkh({})", owner_key(0)),
        &format!("wsh(and_v(v:pk({}),older(1)))", owner_key(1)),
    ]);
    let outpoint = wallet.fund_keychains()[0];
    // An unconfirmed transfer to the timelocked keychain, then a spend of it.
    let mut parent = wallet.payment(&[outpoint], Amount::from_sat(90_000));
    parent.output[0].script_pubkey = wallet.spk(1, 1);
    let parent = wallet.sign(parent);
    let parent_txid = parent.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(parent, 100)]);

    let mut child = wallet.payment(&[OutPoint::new(parent_txid, 0)], Amount::from_sat(80_000));
    child.input[0].sequence = Sequence::from_height(1);
    let child = wallet.sign(child);
    let child_txid = child.compute_txid();
    let _ = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(child, 100)]);

    assert!(is_canonical(&wallet, parent_txid));
    assert!(!is_canonical(&wallet, child_txid));
    assert_eq!(
        unverified(&wallet),
        vec![(child_txid, 0, UnverifiedReason::TimelockNotMet)]
    );
}

/// An absolute height timelock must be met in the block following the tip.
#[test]
fn absolute_height_timelock() {
    for (lock_height, expected) in [
        (TestWallet::TIP_HEIGHT, None),
        (
            TestWallet::TIP_HEIGHT + 1,
            Some(UnverifiedReason::TimelockNotMet),
        ),
    ] {
        let descriptor = format!("wsh(and_v(v:pk({}),after({lock_height})))", owner_key(0));
        let mut wallet = TestWallet::new(&[&descriptor]);
        let outpoints = wallet.fund_keychains();
        let mut tx = wallet.payment(&outpoints, Amount::from_sat(90_000));
        tx.lock_time = absolute::LockTime::from_height(lock_height).unwrap();
        let tx = wallet.sign(tx);
        let txid = tx.compute_txid();
        let _ = wallet.graph.batch_insert_relevant_unconfirmed([(tx, 100)]);

        assert_eq!(
            unverified(&wallet),
            expected
                .map(|reason| (txid, 0, reason))
                .into_iter()
                .collect::<Vec<_>>(),
            "after({lock_height})"
        );
        assert_eq!(
            is_canonical(&wallet, txid),
            expected.is_none(),
            "after({lock_height})"
        );
    }
}

/// Time-based timelocks are compared to the median time of past blocks, which is not available:
/// such spends are only canonical once they confirm.
#[test]
fn time_based_timelock_spend_is_canonical_once_confirmed() {
    // 512 seconds, and a unix timestamp.
    let relative = Sequence::from_512_second_intervals(1);
    let absolute = absolute::LockTime::from_consensus(1_700_000_000);
    for (fragment, sequence, lock_time) in [
        (
            format!("older({})", relative.to_consensus_u32()),
            relative,
            absolute::LockTime::ZERO,
        ),
        (
            format!("after({})", absolute.to_consensus_u32()),
            Sequence::ENABLE_LOCKTIME_NO_RBF,
            absolute,
        ),
    ] {
        let descriptor = format!("wsh(and_v(v:pk({}),{fragment}))", owner_key(0));
        let mut wallet = TestWallet::new(&[&descriptor]);
        let outpoints = wallet.fund_keychains();
        let mut tx = wallet.payment(&outpoints, Amount::from_sat(90_000));
        tx.input[0].sequence = sequence;
        tx.lock_time = lock_time;
        let tx = wallet.sign(tx);
        let txid = tx.compute_txid();
        let _ = wallet.graph.batch_insert_relevant_unconfirmed([(tx, 100)]);

        assert!(!is_canonical(&wallet, txid), "{fragment}");
        assert_eq!(
            unverified(&wallet),
            vec![(txid, 0, UnverifiedReason::TimelockUnverifiable)],
            "{fragment}"
        );

        // Confirmed transactions are not verified.
        let _ = wallet.graph.insert_anchor(
            txid,
            ConfirmationBlockTime {
                block_id: wallet.block_id(TestWallet::TIP_HEIGHT),
                confirmation_time: 0,
            },
        );
        assert_eq!(unverified(&wallet), vec![], "{fragment}");
        assert!(
            wallet.view().tx(txid).unwrap().pos.is_confirmed(),
            "{fragment}"
        );
    }
}
