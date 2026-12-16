//! Tests for the forged-replacement attack: a malicious chain source withholds a transaction we
//! broadcast and returns a conflicting one with invalid signatures that pays an attacker, hoping
//! that the user fee-bumps it.
#![cfg(feature = "miniscript")]

use std::sync::Arc;

use bdk_chain::{
    keychain_txout::KeychainTxOutIndex, local_chain::LocalChain, BlockId, CanonicalParams,
    ConfirmationBlockTime, IndexedTxGraph, RejectedTx, TxRejectedReason, TxUpdate,
};
use bdk_testenv::{hash, utils::parse_descriptor};
use bitcoin::{
    absolute::LockTime, psbt::PsbtSighashType, secp256k1::Secp256k1, transaction::Version, Amount,
    BlockHash, OutPoint, Psbt, ScriptBuf, Sequence, TapSighashType, Transaction, TxIn, TxOut, Txid,
    Witness,
};
use miniscript::{
    descriptor::{DescriptorPublicKey, KeyMap},
    psbt::PsbtExt,
    Descriptor,
};

const XPRV: &str = "tprv8ZgxMBicQKsPd3krDUsBAmtnRsK3rb8u5yi1zhQgMhF1tR8MW7xfE4rnrbbsrbPR52e7rKapu6ztw1jXveJSCGHEriUGZV7mCe88duLp5pj";
const UNSPENDABLE_KEY: &str = "50929b74c1a04954b78b4b6035e97a5e078a5a0f28ec96d547bfee9ace803ac0";
const INVALID_FIRST_INPUT: TxRejectedReason = TxRejectedReason::InvalidInput { input_index: 0 };

fn wpkh() -> String {
    format!("wpkh({XPRV}/0/*)")
}

fn tr() -> String {
    format!("tr({XPRV}/0/*)")
}

fn attacker_spk() -> ScriptBuf {
    ScriptBuf::new_p2wsh(&bitcoin::WScriptHash::from_raw_hash(hash!("attacker")))
}

fn foreign_prevout() -> (OutPoint, TxOut) {
    let txout = TxOut {
        value: Amount::from_sat(1_000),
        script_pubkey: ScriptBuf::new_p2a(),
    };
    (OutPoint::new(hash!("foreign"), 1), txout)
}

/// A wallet owning a single confirmed output.
struct Wallet {
    descriptor: Descriptor<DescriptorPublicKey>,
    keymap: KeyMap,
    chain: LocalChain,
    graph: IndexedTxGraph<ConfirmationBlockTime, KeychainTxOutIndex<()>>,
    funding_tx: Transaction,
}

impl Wallet {
    fn new(descriptor: &str) -> Self {
        let (descriptor, keymap) = parse_descriptor(descriptor);
        let mut index = KeychainTxOutIndex::new(10, false);
        index.insert_descriptor((), descriptor.clone()).unwrap();
        let ((_, spk), _) = index.reveal_next_spk(()).unwrap();

        let funding_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(hash!("funding"), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(100_000),
                script_pubkey: spk,
            }],
        };

        let chain =
            LocalChain::from_blocks([(0, hash!("genesis")), (1, hash!("block 1"))].into()).unwrap();
        let mut graph = IndexedTxGraph::new(index);
        let _ = graph.insert_tx(funding_tx.clone());
        let _ = graph.insert_anchor(funding_tx.compute_txid(), anchor(1, hash!("block 1")));

        Self {
            descriptor,
            keymap,
            chain,
            graph,
            funding_tx,
        }
    }

    /// Creates a signed tx spending the owned output, with an additional input if `foreign`.
    fn signed_spend(
        &self,
        foreign: Option<(OutPoint, TxOut)>,
        sighash_type: Option<PsbtSighashType>,
    ) -> Transaction {
        let secp = Secp256k1::new();
        let mut input = vec![TxIn {
            previous_output: OutPoint::new(self.funding_tx.compute_txid(), 0),
            // Also satisfies `older(6)`.
            sequence: Sequence::from_consensus(6),
            ..Default::default()
        }];
        input.extend(foreign.iter().map(|(op, _)| TxIn {
            previous_output: *op,
            ..Default::default()
        }));
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input,
            output: vec![TxOut {
                value: Amount::from_sat(99_000),
                script_pubkey: ScriptBuf::new_p2wsh(&bitcoin::WScriptHash::from_raw_hash(hash!(
                    "recipient"
                ))),
            }],
        })
        .unwrap();
        psbt.inputs[0].non_witness_utxo = Some(self.funding_tx.clone());
        psbt.inputs[0].witness_utxo = Some(self.funding_tx.output[0].clone());
        psbt.inputs[0].sighash_type = sighash_type;
        if let Some((_, txout)) = foreign {
            psbt.inputs[1].witness_utxo = Some(txout);
        }
        psbt.update_input_with_descriptor(0, &self.descriptor.at_derivation_index(0).unwrap())
            .unwrap();
        // Ignore errors, the foreign input can't be signed.
        let _ = psbt.sign(&self.keymap, &secp);
        psbt.finalize_inp_mut(&secp, 0).unwrap();
        psbt.extract_tx_unchecked_fee_rate()
    }

    fn apply(&mut self, update: TxUpdate<ConfirmationBlockTime>) -> Vec<RejectedTx> {
        self.graph.apply_update(&self.chain, update).1
    }

    fn is_canonical(&self, txid: Txid) -> bool {
        self.chain
            .canonical_view(
                self.graph.graph(),
                self.chain.chain_tip(),
                CanonicalParams::default(),
            )
            .tx(txid)
            .is_some()
    }
}

fn anchor(height: u32, hash: BlockHash) -> ConfirmationBlockTime {
    ConfirmationBlockTime {
        block_id: BlockId { height, hash },
        confirmation_time: 1_000,
    }
}

/// Same inputs and witnesses as `tx`, but paying the attacker: signatures are now invalid.
fn forge(tx: &Transaction) -> Transaction {
    let mut forged = tx.clone();
    for txout in &mut forged.output {
        txout.script_pubkey = attacker_spk();
    }
    forged
}

fn strip_signatures(tx: &Transaction) -> Transaction {
    let mut tx = tx.clone();
    for txin in &mut tx.input {
        txin.script_sig = ScriptBuf::new();
        txin.witness.clear();
    }
    tx
}

fn seen(txs: impl IntoIterator<Item = Transaction>, at: u64) -> TxUpdate<ConfirmationBlockTime> {
    let mut update = TxUpdate::default();
    for tx in txs {
        update.seen_ats.insert((tx.compute_txid(), at));
        update.txs.push(Arc::new(tx));
    }
    update
}

fn summary(rejected: &[RejectedTx]) -> Vec<(Txid, TxRejectedReason)> {
    rejected.iter().map(|r| (r.txid, r.reason)).collect()
}

#[test]
fn forged_conflict_is_rejected_by_apply_update() {
    let mut wallet = Wallet::new(&wpkh());
    let tx = wallet.signed_spend(None, None);
    let txid = tx.compute_txid();
    assert!(wallet.apply(seen([tx.clone()], 100)).is_empty());
    assert!(wallet.is_canonical(txid));

    // An unrelated eviction in the same update must survive.
    let unrelated = OutPoint::new(hash!("unrelated"), 0);
    let mut unrelated_tx = wallet.funding_tx.clone();
    unrelated_tx.input[0].previous_output = unrelated;
    let unrelated_txid = unrelated_tx.compute_txid();
    assert!(wallet.apply(seen([unrelated_tx], 100)).is_empty());
    assert!(wallet.is_canonical(unrelated_txid));

    let forged = forge(&tx);
    let forged_txid = forged.compute_txid();
    let mut update = seen([forged.clone()], 200);
    update.evicted_ats = [(txid, 200), (unrelated_txid, 200)].into();

    // The attack succeeds without verification.
    let mut unverified = wallet.graph.clone();
    let _ = unverified.apply_update_unverified(update.clone());
    let view = wallet.chain.canonical_view(
        unverified.graph(),
        wallet.chain.chain_tip(),
        CanonicalParams::default(),
    );
    assert!(view.tx(forged_txid).is_some() && view.tx(txid).is_none());

    let rejected = wallet.apply(update);
    assert_eq!(summary(&rejected), vec![(forged_txid, INVALID_FIRST_INPUT)]);
    assert_eq!(*rejected[0].tx, forged);
    assert!(wallet.graph.graph().get_tx(forged_txid).is_none());
    assert!(wallet.is_canonical(txid));
    assert!(!wallet.is_canonical(unrelated_txid));
}

#[test]
fn forged_conflict_is_rejected_by_batch_insert() {
    let mut wallet = Wallet::new(&wpkh());
    let tx = wallet.signed_spend(None, None);
    let forged = forge(&tx);

    let (_, rejected) = wallet
        .graph
        .batch_insert_relevant_unconfirmed([(tx.clone(), 100), (forged.clone(), 200)]);
    assert_eq!(
        summary(&rejected),
        vec![(forged.compute_txid(), INVALID_FIRST_INPUT)]
    );
    assert!(wallet.graph.graph().get_tx(forged.compute_txid()).is_none());
    assert!(wallet.is_canonical(tx.compute_txid()));
}

#[test]
fn verification_covers_descriptor_types() {
    for descriptor in [
        format!("pkh({XPRV}/0/*)"),
        wpkh(),
        format!("sh(wpkh({XPRV}/0/*))"),
        format!("wsh(and_v(v:pk({XPRV}/0/*),older(6)))"),
        format!("wsh(sortedmulti(2,{XPRV}/0/*,{XPRV}/1/*))"),
        format!("sh(wsh(multi(1,{XPRV}/0/*,{XPRV}/1/*)))"),
        tr(),
        // Script path spend.
        format!("tr({UNSPENDABLE_KEY},and_v(v:pk({XPRV}/0/*),older(6)))"),
    ] {
        let mut wallet = Wallet::new(&descriptor);
        let tx = wallet.signed_spend(None, None);
        for bad in [forge(&tx), strip_signatures(&tx)] {
            let bad_txid = bad.compute_txid();
            assert_eq!(
                summary(&wallet.apply(seen([bad], 100))),
                vec![(bad_txid, INVALID_FIRST_INPUT)],
                "{descriptor}"
            );
        }
        let txid = tx.compute_txid();
        assert!(wallet.apply(seen([tx], 100)).is_empty(), "{descriptor}");
        assert!(wallet.is_canonical(txid), "{descriptor}");
    }
}

#[test]
fn received_payment_is_not_verified() {
    let mut wallet = Wallet::new(&wpkh());
    let mut tx = wallet.funding_tx.clone();
    tx.input[0].previous_output = foreign_prevout().0;
    let txid = tx.compute_txid();
    assert!(wallet.apply(seen([tx], 100)).is_empty());
    assert!(wallet.is_canonical(txid));
}

#[test]
fn taproot_spend_needs_foreign_prevouts() {
    let mut wallet = Wallet::new(&tr());
    let (foreign_op, foreign_txout) = foreign_prevout();
    let tx = wallet.signed_spend(Some((foreign_op, foreign_txout.clone())), None);
    let txid = tx.compute_txid();

    assert_eq!(
        summary(&wallet.apply(seen([tx.clone()], 100))),
        vec![(txid, TxRejectedReason::MissingPrevouts { input_index: 0 })]
    );

    let mut update = seen([tx], 100);
    update.txouts.insert(foreign_op, foreign_txout);
    assert!(wallet.apply(update).is_empty());
    assert!(wallet.is_canonical(txid));
}

#[test]
fn spends_not_committing_to_foreign_prevouts_are_verified_without_them() {
    let anyone_can_pay = PsbtSighashType::from(TapSighashType::AllPlusAnyoneCanPay);
    for (descriptor, sighash_type) in [(wpkh(), None), (tr(), Some(anyone_can_pay))] {
        let mut wallet = Wallet::new(&descriptor);
        let tx = wallet.signed_spend(Some(foreign_prevout()), sighash_type);
        let forged_txid = forge(&tx).compute_txid();

        let rejected = wallet.apply(seen([tx.clone(), forge(&tx)], 100));
        assert_eq!(rejected.len(), 1, "{descriptor}");
        assert_eq!(rejected[0].txid, forged_txid, "{descriptor}");
        assert!(wallet.is_canonical(tx.compute_txid()), "{descriptor}");
    }
}

/// The graph prefers smaller witnesses, so a bogus copy must not be let through along with a valid
/// copy of the same tx.
#[test]
fn only_valid_copy_of_tx_is_applied() {
    let tx = Wallet::new(&wpkh()).signed_spend(None, None);
    let txid = tx.compute_txid();
    let mut bogus = tx.clone();
    bogus.input[0].witness = Witness::from_slice(&[[0x00]]);
    assert_eq!(bogus.compute_txid(), txid);

    for copies in [[tx.clone(), bogus.clone()], [bogus.clone(), tx.clone()]] {
        let mut wallet = Wallet::new(&wpkh());
        assert!(wallet.apply(seen(copies.clone(), 100)).is_empty());
        assert_eq!(*wallet.graph.graph().get_tx(txid).unwrap(), tx);
        assert!(wallet.is_canonical(txid));

        let mut wallet = Wallet::new(&wpkh());
        let (_, rejected) = wallet
            .graph
            .batch_insert_relevant_unconfirmed(copies.map(|tx| (tx, 100)));
        assert!(rejected.is_empty());
        assert_eq!(*wallet.graph.graph().get_tx(txid).unwrap(), tx);
    }
}

/// A floating txout is only a claim of the chain source: it must not make an owned input look
/// foreign when the full tx is available.
#[test]
fn floating_txout_does_not_hide_owned_prevout() {
    let mut wallet = Wallet::new(&wpkh());
    let forged = forge(&wallet.signed_spend(None, None));
    let funding_tx = wallet.funding_tx.clone();
    wallet.graph = IndexedTxGraph::new(wallet.graph.index.clone());

    let _ = wallet.graph.insert_txout(
        OutPoint::new(funding_tx.compute_txid(), 0),
        TxOut {
            value: funding_tx.output[0].value,
            script_pubkey: attacker_spk(),
        },
    );
    let forged_txid = forged.compute_txid();
    assert_eq!(
        summary(&wallet.apply(seen([funding_tx, forged], 100))),
        vec![(forged_txid, INVALID_FIRST_INPUT)]
    );
}

/// A forged tx may have been persisted before verification was in use. Updates must not refresh it,
/// whether it is mentioned with a `seen_at` or a stale anchor.
#[test]
fn forged_tx_in_graph_is_not_refreshed() {
    let mut wallet = Wallet::new(&wpkh());
    let forged = forge(&wallet.signed_spend(None, None));
    let forged_txid = forged.compute_txid();
    let _ = wallet.graph.insert_tx(forged.clone());
    assert_eq!(
        wallet.graph.verify_owned_inputs(&forged),
        Err(INVALID_FIRST_INPUT)
    );

    let mut seen_update = TxUpdate::default();
    seen_update.seen_ats.insert((forged_txid, 200));
    let mut stale_update = TxUpdate::default();
    stale_update
        .anchors
        .insert((anchor(1, hash!("stale block")), forged_txid));
    for update in [seen_update, stale_update] {
        assert_eq!(
            summary(&wallet.apply(update)),
            vec![(forged_txid, INVALID_FIRST_INPUT)]
        );
        assert!(!wallet.is_canonical(forged_txid));
    }
}

/// Confirmed txs are not verified when applied, and proof of work isn't validated: a malicious
/// source can confirm a forged tx in a fake block, then reorg it away. `verify_owned_inputs` is
/// what callers must rely on before replacing a tx.
#[test]
fn forged_tx_confirmed_in_fake_block_is_caught_by_verify_owned_inputs() {
    let mut wallet = Wallet::new(&wpkh());
    let forged = forge(&wallet.signed_spend(None, None));
    let forged_txid = forged.compute_txid();

    let _ = wallet.chain.insert_block(2, hash!("fake block")).unwrap();
    let mut update = seen([forged], 200);
    update
        .anchors
        .insert((anchor(2, hash!("fake block")), forged_txid));
    assert!(wallet.apply(update).is_empty());

    // Reorg: the forged tx is now unconfirmed, yet canonical.
    wallet.chain =
        LocalChain::from_blocks([(0, hash!("genesis")), (1, hash!("block 1"))].into()).unwrap();
    assert!(wallet.is_canonical(forged_txid));

    let tx = wallet.graph.graph().get_tx(forged_txid).unwrap();
    assert_eq!(
        wallet.graph.verify_owned_inputs(&tx),
        Err(INVALID_FIRST_INPUT)
    );
}
