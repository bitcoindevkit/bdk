//! Tests for the verification of transaction inputs that don't depend on the `miniscript` feature.
//!
//! Key spends are verified with or without the feature. Scripts are only evaluated with it:
//! without it, a script spend only has to reveal the script that the script pubkey commits to.
//!
//! Run these without the feature with:
//!
//! ```sh
//! cargo test -p bdk_chain --no-default-features --features std --lib --tests
//! ```
//!
//! Transactions are signed by hand, as PSBT finalization needs `miniscript`.

use std::collections::BTreeMap;

use bdk_chain::{local_chain::LocalChain, BlockId, TxGraph, UnverifiedReason};
use bitcoin::{
    absolute, ecdsa,
    hashes::Hash,
    key::{Keypair, TweakedPublicKey},
    script::{Builder, PushBytesBuf},
    secp256k1::{All, Message, Secp256k1, SecretKey},
    sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType},
    taproot, transaction, Amount, BlockHash, OutPoint, PublicKey, ScriptBuf, Transaction, TxIn,
    TxOut, Txid, Witness,
};

const TIP_HEIGHT: u32 = 10;

/// The kinds of script pubkey that are spent with a signature for a single key.
#[derive(Debug, Clone, Copy)]
enum KeySpend {
    P2pkh,
    P2wpkh,
    P2shP2wpkh,
    P2trKeyPath,
}

struct Env {
    secp: Secp256k1<All>,
    chain: LocalChain,
    graph: TxGraph<BlockId>,
    secret_key: SecretKey,
}

impl Env {
    fn new() -> Self {
        let chain = LocalChain::from_blocks(
            (0..=TIP_HEIGHT)
                .map(|height| (height, BlockHash::hash(&height.to_be_bytes())))
                .collect::<BTreeMap<_, _>>(),
        )
        .expect("chain has genesis");
        Self {
            secp: Secp256k1::new(),
            chain,
            graph: TxGraph::default(),
            secret_key: SecretKey::from_slice(&[0x42; 32]).expect("valid secret key"),
        }
    }

    fn public_key(&self) -> PublicKey {
        PublicKey::new(self.secret_key.public_key(&self.secp))
    }

    fn keypair(&self) -> Keypair {
        Keypair::from_secret_key(&self.secp, &self.secret_key)
    }

    /// The P2WPKH script pubkey of our key.
    fn p2wpkh(&self) -> ScriptBuf {
        ScriptBuf::new_p2wpkh(&self.public_key().wpubkey_hash().expect("compressed key"))
    }

    /// The script `<public key> OP_CHECKSIG`.
    fn checksig_script(&self) -> ScriptBuf {
        Builder::new()
            .push_key(&self.public_key())
            .push_opcode(bitcoin::opcodes::all::OP_CHECKSIG)
            .into_script()
    }

    /// The script pubkey of `kind` for our key.
    fn spk(&self, kind: KeySpend) -> ScriptBuf {
        match kind {
            KeySpend::P2pkh => ScriptBuf::new_p2pkh(&self.public_key().pubkey_hash()),
            KeySpend::P2wpkh => self.p2wpkh(),
            KeySpend::P2shP2wpkh => ScriptBuf::new_p2sh(&self.p2wpkh().script_hash()),
            // Our key is used as the output key, without a tweak.
            KeySpend::P2trKeyPath => ScriptBuf::new_p2tr_tweaked(
                TweakedPublicKey::dangerous_assume_tweaked(self.keypair().x_only_public_key().0),
            ),
        }
    }

    /// Inserts a transaction confirmed in block 1 that pays 100k sats to `spk`, and returns the
    /// outpoint of that output.
    fn fund(&mut self, spk: ScriptBuf) -> OutPoint {
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Hash::hash(spk.as_bytes()), 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(100_000),
                script_pubkey: spk,
            }],
        };
        let txid = tx.compute_txid();
        let _ = self.graph.insert_tx(tx);
        let _ = self
            .graph
            .insert_anchor(txid, self.chain.get(1).expect("block exists").block_id());
        OutPoint::new(txid, 0)
    }

    /// An unsigned transaction that spends `inputs`.
    fn spend(&self, inputs: &[OutPoint]) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: inputs
                .iter()
                .map(|&previous_output| TxIn {
                    previous_output,
                    ..Default::default()
                })
                .collect(),
            output: vec![TxOut {
                value: Amount::from_sat(90_000),
                script_pubkey: ScriptBuf::new_p2a(),
            }],
        }
    }

    /// Signs input `vin` of `tx`, which spends an output of `kind` for our key.
    ///
    /// `prevouts` are the previous outputs of all the inputs of `tx`.
    fn sign(&self, tx: &mut Transaction, vin: usize, kind: KeySpend, prevouts: &[TxOut]) {
        let prevout = &prevouts[vin];
        let sign_ecdsa = |sighash: [u8; 32]| ecdsa::Signature {
            signature: self
                .secp
                .sign_ecdsa(&Message::from_digest(sighash), &self.secret_key),
            sighash_type: EcdsaSighashType::All,
        };
        let push = |bytes: Vec<u8>| PushBytesBuf::try_from(bytes).expect("fits in a push");
        let p2wpkh_witness = |tx: &Transaction| {
            let sighash = SighashCache::new(tx)
                .p2wpkh_signature_hash(vin, &self.p2wpkh(), prevout.value, EcdsaSighashType::All)
                .expect("input exists");
            Witness::p2wpkh(
                &sign_ecdsa(sighash.to_byte_array()),
                &self.public_key().inner,
            )
        };
        match kind {
            KeySpend::P2pkh => {
                let sighash = SighashCache::new(&*tx)
                    .legacy_signature_hash(
                        vin,
                        &prevout.script_pubkey,
                        EcdsaSighashType::All.to_u32(),
                    )
                    .expect("input exists");
                tx.input[vin].script_sig = Builder::new()
                    .push_slice(push(sign_ecdsa(sighash.to_byte_array()).to_vec()))
                    .push_key(&self.public_key())
                    .into_script();
            }
            KeySpend::P2wpkh => tx.input[vin].witness = p2wpkh_witness(tx),
            KeySpend::P2shP2wpkh => {
                tx.input[vin].witness = p2wpkh_witness(tx);
                tx.input[vin].script_sig = Builder::new()
                    .push_slice(push(self.p2wpkh().into_bytes()))
                    .into_script();
            }
            KeySpend::P2trKeyPath => {
                let sighash = SighashCache::new(&*tx)
                    .taproot_key_spend_signature_hash(
                        vin,
                        &Prevouts::All(prevouts),
                        TapSighashType::Default,
                    )
                    .expect("prevouts match inputs");
                let signature = taproot::Signature {
                    signature: self.secp.sign_schnorr_no_aux_rand(
                        &Message::from_digest(sighash.to_byte_array()),
                        &self.keypair(),
                    ),
                    sighash_type: TapSighashType::Default,
                };
                tx.input[vin].witness = Witness::p2tr_key_spend(&signature);
            }
        }
    }

    /// Inserts `tx` as unconfirmed, and returns whether it is canonical along with why it failed
    /// verification, if it did.
    fn insert_unconfirmed(&mut self, tx: Transaction) -> (bool, Option<(usize, UnverifiedReason)>) {
        let txid = tx.compute_txid();
        let _ = self.graph.insert_tx(tx);
        let _ = self.graph.insert_seen_at(txid, 100);
        self.canonical_status(txid)
    }

    fn canonical_status(&self, txid: Txid) -> (bool, Option<(usize, UnverifiedReason)>) {
        let view =
            self.chain
                .canonical_view(&self.graph, self.chain.tip().block_id(), Default::default());
        let unverified = view
            .unverified_txs()
            .iter()
            .find(|unverified| unverified.txid == txid)
            .map(|unverified| (unverified.input_index, unverified.reason));
        (view.tx(txid).is_some(), unverified)
    }
}

/// Key spends are verified: signed ones are canonical, forged and unsigned ones are not.
#[test]
fn key_spends_are_verified() {
    for kind in [
        KeySpend::P2pkh,
        KeySpend::P2wpkh,
        KeySpend::P2shP2wpkh,
        KeySpend::P2trKeyPath,
    ] {
        let mut env = Env::new();
        let outpoint = env.fund(env.spk(kind));
        let prevouts = [env.graph.get_txout(outpoint).unwrap().clone()];
        let unsigned = env.spend(&[outpoint]);
        let mut signed = unsigned.clone();
        env.sign(&mut signed, 0, kind, &prevouts);
        // The signature commits to the outputs.
        let mut forged = signed.clone();
        forged.output[0].value = Amount::from_sat(80_000);

        for bad in [forged, unsigned] {
            let mut env = Env::new();
            env.fund(env.spk(kind));
            assert_eq!(
                env.insert_unconfirmed(bad),
                (false, Some((0, UnverifiedReason::Invalid))),
                "{kind:?}: invalid spend must not be canonical"
            );
        }
        assert_eq!(
            env.insert_unconfirmed(signed),
            (true, None),
            "{kind:?}: valid spend must be canonical"
        );
    }
}

/// A key spend by another key than the one the script pubkey commits to is invalid.
#[test]
fn key_spends_must_use_the_committed_key() {
    for kind in [KeySpend::P2pkh, KeySpend::P2wpkh, KeySpend::P2shP2wpkh] {
        let mut env = Env::new();
        let outpoint = env.fund(env.spk(kind));
        let prevouts = [env.graph.get_txout(outpoint).unwrap().clone()];
        // Validly signed, but by the key of an attacker.
        let attacker = Env {
            secret_key: SecretKey::from_slice(&[0x66; 32]).unwrap(),
            ..Env::new()
        };
        let mut tx = env.spend(&[outpoint]);
        attacker.sign(&mut tx, 0, kind, &prevouts);

        assert_eq!(
            env.insert_unconfirmed(tx),
            (false, Some((0, UnverifiedReason::Invalid))),
            "{kind:?}"
        );
    }
}

/// A taproot key spend can only be verified once all the previous outputs are known.
#[test]
fn taproot_key_spend_needs_all_prevouts() {
    let mut env = Env::new();
    let outpoint = env.fund(env.spk(KeySpend::P2trKeyPath));
    // A pay-to-anchor output that the graph doesn't know: anyone can spend it.
    let foreign_op = OutPoint::new(Hash::hash(b"foreign"), 0);
    let foreign_txout = TxOut {
        value: Amount::from_sat(1_000),
        script_pubkey: ScriptBuf::new_p2a(),
    };
    let prevouts = [
        foreign_txout.clone(),
        env.graph.get_txout(outpoint).unwrap().clone(),
    ];
    let mut tx = env.spend(&[foreign_op, outpoint]);
    env.sign(&mut tx, 1, KeySpend::P2trKeyPath, &prevouts);
    let txid = tx.compute_txid();

    assert_eq!(
        env.insert_unconfirmed(tx),
        (false, Some((1, UnverifiedReason::MissingPrevouts)))
    );

    let _ = env.graph.insert_txout(foreign_op, foreign_txout);
    assert_eq!(env.canonical_status(txid), (true, None));
}

/// A script spend must reveal the script that the script pubkey commits to, whether or not
/// scripts are evaluated.
#[test]
fn script_spend_must_reveal_the_committed_script() {
    let mut env = Env::new();
    let outpoint = env.fund(ScriptBuf::new_p2wsh(&env.checksig_script().wscript_hash()));
    let mut tx = env.spend(&[outpoint]);
    // `OP_TRUE`, which anyone could satisfy.
    tx.input[0].witness.push([0x51]);

    assert_eq!(
        env.insert_unconfirmed(tx),
        (false, Some((0, UnverifiedReason::Invalid)))
    );
}

/// A forged script spend that reveals the committed script, without a valid signature.
fn forged_script_spend(env: &mut Env) -> Transaction {
    let script = env.checksig_script();
    let outpoint = env.fund(ScriptBuf::new_p2wsh(&script.wscript_hash()));
    let mut tx = env.spend(&[outpoint]);
    tx.input[0].witness.push([]);
    tx.input[0].witness.push(script.as_bytes());
    tx
}

/// Without the `miniscript` feature scripts are not evaluated: a forged script spend that reveals
/// the committed script is **not** detected. This is the documented limitation of building without
/// the feature.
#[cfg(not(feature = "miniscript"))]
#[test]
fn forged_script_spend_is_not_detected_without_miniscript() {
    let mut env = Env::new();
    let tx = forged_script_spend(&mut env);

    assert_eq!(env.insert_unconfirmed(tx), (true, None));
}

/// With the `miniscript` feature scripts are evaluated: a forged script spend is not canonical.
#[cfg(feature = "miniscript")]
#[test]
fn forged_script_spend_is_detected_with_miniscript() {
    let mut env = Env::new();
    let tx = forged_script_spend(&mut env);

    assert_eq!(
        env.insert_unconfirmed(tx),
        (false, Some((0, UnverifiedReason::Invalid)))
    );
}
