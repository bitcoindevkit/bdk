#![cfg(feature = "miniscript")]
#![allow(dead_code)]

use std::collections::BTreeMap;

use bdk_chain::{
    keychain_txout::KeychainTxOutIndex, local_chain::LocalChain, BlockId, CanonicalParams,
    CanonicalView, ConfirmationBlockTime, IndexedTxGraph,
};
use bitcoin::{
    absolute, bip32::Xpriv, hashes::Hash, secp256k1::Secp256k1, transaction, Amount, BlockHash,
    Network, OutPoint, Psbt, ScriptBuf, Sequence, Transaction, TxIn, TxOut, WPubkeyHash,
};
use miniscript::{psbt::PsbtExt, Descriptor, DescriptorPublicKey};

/// Master key of the wallet under test.
pub fn owner_master() -> Xpriv {
    Xpriv::new_master(Network::Regtest, b"bdk_chain owner seed").expect("valid seed")
}

/// Master key of another party, e.g. a cosigner.
pub fn other_master() -> Xpriv {
    Xpriv::new_master(Network::Regtest, b"bdk_chain other seed").expect("valid seed")
}

/// A wildcard descriptor key of the wallet under test. Each `n` gives a different key.
pub fn owner_key(n: u32) -> String {
    format!("{}/{n}h/*", owner_master())
}

/// A wildcard descriptor key of another party. Each `n` gives a different key.
pub fn other_key(n: u32) -> String {
    format!("{}/{n}h/*", other_master())
}

/// A script pubkey that is not owned by any test wallet.
pub fn foreign_spk() -> ScriptBuf {
    ScriptBuf::new_p2wpkh(&WPubkeyHash::hash(b"recipient"))
}

/// An [`IndexedTxGraph`] and [`LocalChain`] tracking descriptors with known private keys, so that
/// tests can create validly signed transactions.
pub struct TestWallet {
    pub graph: IndexedTxGraph<ConfirmationBlockTime, KeychainTxOutIndex<usize>>,
    pub chain: LocalChain,
    descriptors: Vec<Descriptor<DescriptorPublicKey>>,
}

impl TestWallet {
    /// Height of the chain tip of a new [`TestWallet`].
    pub const TIP_HEIGHT: u32 = 100;

    /// Creates a wallet tracking `descriptors`. The keychain of a descriptor is its position.
    ///
    /// Descriptors should be built with [`owner_key`] (and [`other_key`]).
    pub fn new(descriptors: &[&str]) -> Self {
        let secp = Secp256k1::new();
        let mut index = KeychainTxOutIndex::new(10, true);
        let descriptors = descriptors
            .iter()
            .enumerate()
            .map(|(keychain, descriptor)| {
                let (descriptor, _) =
                    Descriptor::<DescriptorPublicKey>::parse_descriptor(&secp, descriptor)
                        .expect("valid descriptor");
                let _ = index
                    .insert_descriptor(keychain, descriptor.clone())
                    .expect("descriptors must not overlap");
                descriptor
            })
            .collect();
        let chain = LocalChain::from_blocks(
            (0..=Self::TIP_HEIGHT)
                .map(|height| (height, BlockHash::hash(&height.to_be_bytes())))
                .collect::<BTreeMap<_, _>>(),
        )
        .expect("chain has genesis");
        Self {
            graph: IndexedTxGraph::new(index),
            chain,
            descriptors,
        }
    }

    /// The script pubkey of `keychain` at derivation `index`.
    pub fn spk(&self, keychain: usize, index: u32) -> ScriptBuf {
        self.descriptors[keychain]
            .at_derivation_index(index)
            .expect("valid index")
            .script_pubkey()
    }

    /// The id of the block at `height`.
    pub fn block_id(&self, height: u32) -> BlockId {
        self.chain.get(height).expect("block exists").block_id()
    }

    /// Inserts a transaction confirmed at `height` that pays `value` to `spk`, and returns the
    /// outpoint of that output.
    pub fn fund(&mut self, spk: ScriptBuf, value: Amount, height: u32) -> OutPoint {
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                // Unique previous output, so that funding transactions don't conflict.
                previous_output: OutPoint::new(Hash::hash(spk.as_bytes()), height),
                ..Default::default()
            }],
            output: vec![TxOut {
                value,
                script_pubkey: spk,
            }],
        };
        let txid = tx.compute_txid();
        let _ = self.graph.insert_tx(tx);
        let _ = self.graph.insert_anchor(
            txid,
            ConfirmationBlockTime {
                block_id: self.block_id(height),
                confirmation_time: height as u64,
            },
        );
        OutPoint::new(txid, 0)
    }

    /// Funds the first address of each keychain with 100k sats in block 1, and returns the
    /// outpoints.
    pub fn fund_keychains(&mut self) -> Vec<OutPoint> {
        (0..self.descriptors.len())
            .map(|keychain| self.fund(self.spk(keychain, 0), Amount::from_sat(100_000), 1))
            .collect()
    }

    /// Creates a PSBT for `tx` with [`psbt_for`].
    pub fn psbt(&self, tx: Transaction, foreign_prevouts: &[(OutPoint, TxOut)]) -> Psbt {
        psbt_for(&self.graph, tx, foreign_prevouts)
    }

    /// Signs `psbt` with [`sign_psbt`].
    pub fn sign_psbt(&self, psbt: Psbt, signers: &[Xpriv]) -> Transaction {
        sign_psbt(psbt, signers)
    }

    /// Signs the inputs of `tx` that spend outputs of the wallet with the keys of the owner.
    pub fn sign(&self, tx: Transaction) -> Transaction {
        self.sign_psbt(self.psbt(tx, &[]), &[owner_master()])
    }

    /// The canonical view of the wallet at the chain tip.
    pub fn view(&self) -> CanonicalView<ConfirmationBlockTime> {
        self.chain.canonical_view(
            self.graph.graph(),
            self.chain.tip().block_id(),
            CanonicalParams::default(),
        )
    }

    /// The owned outpoints that are unspent in the canonical view of the wallet.
    pub fn unspent(&self) -> Vec<OutPoint> {
        self.view()
            .filter_unspent_outpoints(self.graph.index.outpoints().iter().cloned())
            .map(|(_, txout)| txout.outpoint)
            .collect()
    }

    /// An unsigned transaction spending `inputs` and paying `value` to [`foreign_spk`].
    pub fn payment(&self, inputs: &[OutPoint], value: Amount) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: inputs
                .iter()
                .map(|&previous_output| TxIn {
                    previous_output,
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    ..Default::default()
                })
                .collect(),
            output: vec![TxOut {
                value,
                script_pubkey: foreign_spk(),
            }],
        }
    }
}

/// Creates a PSBT for `tx` (which must be unsigned), ready to be signed.
///
/// Previous outputs are taken from `graph`, then from `extra_prevouts`. Inputs that spend outputs
/// owned by the indexer of `graph` are updated with their descriptor.
pub fn psbt_for<A, K: Clone + Ord + core::fmt::Debug>(
    graph: &IndexedTxGraph<A, KeychainTxOutIndex<K>>,
    tx: Transaction,
    extra_prevouts: &[(OutPoint, TxOut)],
) -> Psbt {
    let mut psbt = Psbt::from_unsigned_tx(tx).expect("tx must be unsigned");
    for vin in 0..psbt.inputs.len() {
        let outpoint = psbt.unsigned_tx.input[vin].previous_output;
        let prevout = graph.graph().get_txout(outpoint).cloned().or_else(|| {
            extra_prevouts
                .iter()
                .find(|(op, _)| *op == outpoint)
                .map(|(_, txout)| txout.clone())
        });
        let Some(prevout) = prevout else { continue };
        psbt.inputs[vin].witness_utxo = Some(prevout.clone());
        let Some((keychain, index)) = graph.index.index_of_spk(prevout.script_pubkey).cloned()
        else {
            continue;
        };
        let descriptor = graph
            .index
            .get_descriptor(keychain)
            .expect("keychain has a descriptor")
            .at_derivation_index(index)
            .expect("valid index");
        // Spends of legacy outputs are signed against the whole previous transaction.
        if descriptor.desc_type().segwit_version().is_none() {
            psbt.inputs[vin].witness_utxo = None;
            psbt.inputs[vin].non_witness_utxo = graph
                .graph()
                .get_tx(outpoint.txid)
                .map(|tx| tx.as_ref().clone());
        }
        psbt.update_input_with_descriptor(vin, &descriptor)
            .expect("descriptor matches prevout");
    }
    psbt
}

/// Signs `psbt` with the keys of `signers`, finalizes the inputs that can be and extracts the
/// transaction.
///
/// A signer must be the master key that the descriptor keys are derived from.
pub fn sign_psbt(mut psbt: Psbt, signers: &[Xpriv]) -> Transaction {
    let secp = Secp256k1::new();
    for signer in signers {
        // Ignore errors: some inputs may not be signable with this key.
        let _ = psbt.sign(signer, &secp);
    }
    for vin in 0..psbt.inputs.len() {
        let _ = psbt.finalize_inp_mut(&secp, vin);
    }
    psbt.extract_tx_unchecked_fee_rate()
}

/// A script pubkey controlled by an attacker.
pub fn attacker_spk() -> ScriptBuf {
    ScriptBuf::new_p2wpkh(&WPubkeyHash::hash(b"attacker"))
}

/// Forges a conflict of `tx`: same inputs, `script_sig`s and witnesses, but every output pays the
/// attacker. The signatures commit to the original outputs so they are now invalid.
pub fn forge(tx: &Transaction) -> Transaction {
    let mut forged = tx.clone();
    for txout in &mut forged.output {
        txout.script_pubkey = attacker_spk();
    }
    forged
}

/// A copy of `tx` without `script_sig`s and witnesses.
pub fn strip_signatures(tx: &Transaction) -> Transaction {
    let mut unsigned = tx.clone();
    for txin in &mut unsigned.input {
        txin.script_sig = ScriptBuf::new();
        txin.witness.clear();
    }
    unsigned
}
