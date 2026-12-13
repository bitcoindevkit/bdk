//! Verification of the inputs of unconfirmed transactions.
//!
//! Chain sources are not trusted to only return valid unconfirmed transactions. A malicious source
//! can forge a transaction that spends our outputs to its own address, with missing or invalid
//! signatures, and present it in place of a transaction we broadcast. If such a transaction were
//! treated as canonical, replacing it (e.g. to bump its fee) would produce a *valid* transaction
//! that pays the forger.
//!
//! To prevent this, the inputs of unconfirmed transactions are verified against the outputs they
//! spend during canonicalization (see [`CanonicalTask`]). A transaction with an input that fails
//! is not canonical, and is reported by [`Canonical::unverified_txs`]. Transactions anchored in
//! the best chain are not verified: a block is trusted to only contain valid transactions.
//!
//! [`TxGraph::unverified_txs`] lists every transaction of a graph that fails verification,
//! independently of canonicalization.
//!
//! # What is verified
//!
//! Every input whose previous output is in the [`TxGraph`] is verified. Inputs whose previous
//! output is unknown are not. **To be protected, the previous outputs of the inputs you care about
//! must be in the graph**: this is the case for the outputs you own, as long as the transactions
//! (or floating outputs) that created them are inserted.
//!
//! How an input is verified depends on the script pubkey it spends:
//!
//! * **Key spends** (P2PKH, P2WPKH, P2SH-P2WPKH and P2TR key path): the signature must be valid for
//!   the public key that the script pubkey commits to.
//! * **Script spends** (P2SH, P2WSH, P2SH-P2WSH, P2TR script path and bare scripts): the script
//!   revealed by the input must be the one that the script pubkey commits to. With the `miniscript`
//!   feature, the script must also be satisfied by the input, see below.
//! * **Anything else** (e.g. unknown witness versions) is not verified.
//!
//! Taproot signatures commit to the previous outputs of *all* the inputs of the transaction,
//! unless they use `SIGHASH_ANYONECANPAY`. A taproot input can therefore only be verified if every
//! previous output of the transaction is in the graph, and fails verification otherwise
//! ([`UnverifiedReason::MissingPrevouts`]). Chain sources should provide the previous outputs of
//! unconfirmed transactions, as [`TxUpdate::txouts`](crate::tx_graph::TxUpdate::txouts).
//!
//! This is **not** consensus validation. Amounts, double spends and inputs whose previous output is
//! unknown are not checked, so a transaction that passes is not necessarily valid. It is also
//! stricter than consensus in places where relay policy is (e.g. high-S signatures are rejected).
//! A forger can't produce the signatures of the inputs we own though, which is what matters here.
//!
//! Verification fails closed: an input that should be verifiable but can't be is treated like an
//! invalid one. [`UnverifiedReason`] tells the cases apart.
//!
//! # The `miniscript` feature
//!
//! Scripts are evaluated with the `miniscript` interpreter, which handles the scripts that can be
//! expressed as miniscript (this includes every script of a descriptor). Scripts that can't are
//! not evaluated.
//!
//! **Without the `miniscript` feature no script is evaluated.** Key spends are still verified, but
//! script spends only have their commitment checked: a forged spend of a P2SH, P2WSH or taproot
//! script path output that reveals the right script is **not** detected.
//!
//! [`TxGraph`]: crate::TxGraph
//! [`TxGraph::unverified_txs`]: crate::TxGraph::unverified_txs
//! [`CanonicalTask`]: crate::CanonicalTask
//! [`Canonical::unverified_txs`]: crate::Canonical::unverified_txs

use crate::TxGraph;
use alloc::sync::Arc;
use alloc::vec::Vec;
use bitcoin::hashes::{hash160, sha256, Hash};
use bitcoin::script::Instruction;
use bitcoin::secp256k1::{Message, Secp256k1, VerifyOnly, XOnlyPublicKey};
use bitcoin::sighash::{Annex, Prevouts, SighashCache, TaprootError};
use bitcoin::taproot::{ControlBlock, LeafVersion};
use bitcoin::{ecdsa, taproot, Amount, PublicKey, Script, ScriptBuf, Transaction, TxOut, Txid};
use core::fmt;

/// Why an input failed verification.
///
/// Refer to the [module-level documentation] for more.
///
/// [module-level documentation]: crate::tx_verify
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UnverifiedReason {
    /// The input does not satisfy the script pubkey it spends: signatures (or other parts of the
    /// satisfaction) are missing or invalid.
    ///
    /// The transaction can't be valid. A chain source that returned it as unconfirmed is likely
    /// malicious.
    Invalid,
    /// The input spends a taproot output and the previous outputs of some other inputs are
    /// unknown.
    ///
    /// Taproot signatures commit to the previous outputs of all the inputs (unless they use
    /// `SIGHASH_ANYONECANPAY`), so the input may be validly signed but can't be verified. This is
    /// expected when the chain source did not provide the previous outputs of a transaction. The
    /// transaction verifies once they are inserted into the graph.
    MissingPrevouts,
    /// The input uses a feature that can't be evaluated (a taproot annex in a script path spend).
    Unsupported,
}

impl fmt::Display for UnverifiedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => write!(f, "the script pubkey is not satisfied"),
            Self::MissingPrevouts => {
                write!(
                    f,
                    "previous outputs needed to verify a taproot spend are missing"
                )
            }
            Self::Unsupported => write!(f, "the spend uses an unsupported feature"),
        }
    }
}

/// A transaction with an input that failed verification.
///
/// Only the first failing input is reported. Refer to the [module-level documentation] for more.
///
/// [module-level documentation]: crate::tx_verify
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedTx {
    /// Txid of the transaction.
    pub txid: Txid,
    /// The transaction.
    pub tx: Arc<Transaction>,
    /// Index of the input that failed verification.
    pub input_index: usize,
    /// Why the input failed verification.
    pub reason: UnverifiedReason,
}

impl fmt::Display for UnverifiedTx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "input {} of transaction {} failed verification: {}",
            self.input_index, self.txid, self.reason
        )
    }
}

/// The outcome of verifying an input that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verified {
    /// The input satisfies the script pubkey it spends.
    Satisfied,
    /// The script pubkey is of a kind that is not verified.
    Skipped,
}

/// Verifies the inputs of transactions.
pub(crate) struct Verifier {
    secp: Secp256k1<VerifyOnly>,
}

impl Verifier {
    pub fn new() -> Self {
        Self {
            secp: Secp256k1::verification_only(),
        }
    }

    /// Verifies the inputs of `tx` whose previous output is in `graph`.
    ///
    /// On failure, returns the index of the first input that failed and the reason.
    pub fn verify<A>(
        &self,
        graph: &TxGraph<A>,
        tx: &Transaction,
    ) -> Result<(), (usize, UnverifiedReason)> {
        let prevouts: Vec<Option<&TxOut>> = tx
            .input
            .iter()
            .map(|txin| graph.get_txout(txin.previous_output))
            .collect();
        let all_prevouts: Option<Vec<&TxOut>> = prevouts.iter().copied().collect();

        for (vin, prevout) in prevouts.iter().enumerate() {
            let Some(prevout) = prevout else { continue };
            // Taproot signatures commit to all the prevouts, except `SIGHASH_ANYONECANPAY` ones
            // which only commit to the input's own. Legacy and segwit v0 signatures never commit
            // to the `TxOut`s of other inputs. So we pass all the prevouts if we know them, and
            // otherwise let taproot signatures that need them fail.
            let sighash_prevouts = match &all_prevouts {
                Some(all) => Prevouts::All(all),
                None => Prevouts::One(vin, *prevout),
            };
            self.verify_input(tx, vin, prevout, &sighash_prevouts)
                .map_err(|reason| (vin, reason))?;
        }

        Ok(())
    }

    /// Verifies that input `vin` of `tx` satisfies the script pubkey of `prevout`.
    fn verify_input(
        &self,
        tx: &Transaction,
        vin: usize,
        prevout: &TxOut,
        prevouts: &Prevouts<&TxOut>,
    ) -> Result<Verified, UnverifiedReason> {
        use UnverifiedReason::Invalid;
        let txin = &tx.input[vin];
        let spk = prevout.script_pubkey.as_script();

        if spk.is_p2pkh() {
            return self.verify_p2pkh(tx, vin, spk);
        }

        if spk.is_p2sh() {
            // BIP-16: the `script_sig` only pushes data, and the last push is the redeem script.
            if !txin.script_sig.is_push_only() {
                return Err(Invalid);
            }
            let redeem_script = match txin.script_sig.instructions().last() {
                Some(Ok(Instruction::PushBytes(bytes))) => Script::from_bytes(bytes.as_bytes()),
                _ => return Err(Invalid),
            };
            if *spk != ScriptBuf::new_p2sh(&redeem_script.script_hash()) {
                return Err(Invalid);
            }
            if redeem_script.is_p2wpkh() || redeem_script.is_p2wsh() {
                // BIP-141: the `script_sig` is exactly the push of the witness program.
                if txin.script_sig.instructions().count() != 1 {
                    return Err(Invalid);
                }
                if redeem_script.is_p2wpkh() {
                    return self.verify_p2wpkh(tx, vin, redeem_script, prevout.value);
                }
                check_witness_script(redeem_script, tx, vin)?;
            }
            return self.eval_script(tx, vin, prevout, prevouts);
        }

        if spk.is_witness_program() {
            // BIP-141: the `script_sig` of a native witness spend is empty.
            let is_known_program = spk.is_p2wpkh() || spk.is_p2wsh() || spk.is_p2tr();
            if is_known_program && !txin.script_sig.is_empty() {
                return Err(Invalid);
            }
            if spk.is_p2wpkh() {
                return self.verify_p2wpkh(tx, vin, spk, prevout.value);
            }
            if spk.is_p2wsh() {
                check_witness_script(spk, tx, vin)?;
                return self.eval_script(tx, vin, prevout, prevouts);
            }
            if spk.is_p2tr() {
                return self.verify_p2tr(tx, vin, prevout, prevouts);
            }
            // Other witness programs have no rules we can check (e.g. pay-to-anchor).
            return Ok(Verified::Skipped);
        }

        // A bare script.
        self.eval_script(tx, vin, prevout, prevouts)
    }

    /// Verifies a P2PKH spend: the `script_sig` pushes a signature and the public key.
    fn verify_p2pkh(
        &self,
        tx: &Transaction,
        vin: usize,
        spk: &Script,
    ) -> Result<Verified, UnverifiedReason> {
        use UnverifiedReason::Invalid;
        let txin = &tx.input[vin];
        if !txin.witness.is_empty() {
            return Err(Invalid);
        }
        let mut pushes = txin.script_sig.instructions();
        let (sig, pubkey) = match (pushes.next(), pushes.next(), pushes.next()) {
            (
                Some(Ok(Instruction::PushBytes(sig))),
                Some(Ok(Instruction::PushBytes(pubkey))),
                None,
            ) => (sig.as_bytes(), pubkey.as_bytes()),
            _ => return Err(Invalid),
        };
        let sig = ecdsa::Signature::from_slice(sig).map_err(|_| Invalid)?;
        let pubkey = PublicKey::from_slice(pubkey).map_err(|_| Invalid)?;
        if *spk != ScriptBuf::new_p2pkh(&pubkey.pubkey_hash()) {
            return Err(Invalid);
        }
        let sighash = SighashCache::new(tx)
            .legacy_signature_hash(vin, spk, sig.sighash_type.to_u32())
            .map_err(|_| Invalid)?;
        self.verify_ecdsa(sighash.to_byte_array(), &sig, &pubkey)
    }

    /// Verifies a P2WPKH spend: the witness is a signature and the public key.
    ///
    /// `program` is the P2WPKH witness program: the script pubkey, or the redeem script of a
    /// P2SH-P2WPKH spend.
    fn verify_p2wpkh(
        &self,
        tx: &Transaction,
        vin: usize,
        program: &Script,
        value: Amount,
    ) -> Result<Verified, UnverifiedReason> {
        use UnverifiedReason::Invalid;
        let witness = &tx.input[vin].witness;
        let (sig, pubkey_bytes) = match (witness.nth(0), witness.nth(1), witness.len()) {
            (Some(sig), Some(pubkey), 2) => (sig, pubkey),
            _ => return Err(Invalid),
        };
        let sig = ecdsa::Signature::from_slice(sig).map_err(|_| Invalid)?;
        let pubkey = PublicKey::from_slice(pubkey_bytes).map_err(|_| Invalid)?;
        // The program is `OP_0 <20-byte hash of the public key>`.
        if program.as_bytes()[2..] != hash160::Hash::hash(pubkey_bytes).to_byte_array() {
            return Err(Invalid);
        }
        let sighash = SighashCache::new(tx)
            .p2wpkh_signature_hash(vin, program, value, sig.sighash_type)
            .map_err(|_| Invalid)?;
        self.verify_ecdsa(sighash.to_byte_array(), &sig, &pubkey)
    }

    fn verify_ecdsa(
        &self,
        sighash: [u8; 32],
        sig: &ecdsa::Signature,
        pubkey: &PublicKey,
    ) -> Result<Verified, UnverifiedReason> {
        self.secp
            .verify_ecdsa(
                &Message::from_digest(sighash),
                &sig.signature,
                &pubkey.inner,
            )
            .map(|_| Verified::Satisfied)
            .map_err(|_| UnverifiedReason::Invalid)
    }

    /// Verifies a P2TR spend.
    ///
    /// A key path spend is verified here. For a script path spend, the script must be committed to
    /// by the output key, and is then evaluated.
    fn verify_p2tr(
        &self,
        tx: &Transaction,
        vin: usize,
        prevout: &TxOut,
        prevouts: &Prevouts<&TxOut>,
    ) -> Result<Verified, UnverifiedReason> {
        use UnverifiedReason::Invalid;
        let witness = &tx.input[vin].witness;
        // The script pubkey is `OP_1 <32-byte output key>`.
        let output_key = XOnlyPublicKey::from_slice(&prevout.script_pubkey.as_bytes()[2..])
            .map_err(|_| Invalid)?;

        // BIP-341: with at least two witness elements, a last one starting with 0x50 is the annex.
        let annex = match witness.last() {
            Some(last) if witness.len() >= 2 => Annex::new(last).ok(),
            _ => None,
        };
        let n_elements = witness.len() - annex.is_some() as usize;

        match n_elements {
            0 => Err(Invalid),
            // Key path spend: the witness is a signature for the output key.
            1 => {
                let sig = witness.nth(0).ok_or(Invalid)?;
                // BIP-341: the default sighash type is encoded by a 64-byte signature. A 65-byte
                // signature with a zero sighash type byte is invalid.
                if sig.len() == 65 && sig[64] == 0x00 {
                    return Err(Invalid);
                }
                let sig = taproot::Signature::from_slice(sig).map_err(|_| Invalid)?;
                let sighash = SighashCache::new(tx)
                    .taproot_signature_hash(vin, prevouts, annex, None, sig.sighash_type)
                    .map_err(|err| match err {
                        // The signature commits to prevouts that we don't know.
                        TaprootError::PrevoutsKind(_) => UnverifiedReason::MissingPrevouts,
                        _ => Invalid,
                    })?;
                self.secp
                    .verify_schnorr(
                        &sig.signature,
                        &Message::from_digest(sighash.to_byte_array()),
                        &output_key,
                    )
                    .map(|_| Verified::Satisfied)
                    .map_err(|_| Invalid)
            }
            // Script path spend: the last two elements are the script and the control block.
            _ => {
                let script = witness.nth(n_elements - 2).ok_or(Invalid)?;
                let control_block = witness.nth(n_elements - 1).ok_or(Invalid)?;
                let control_block = ControlBlock::decode(control_block).map_err(|_| Invalid)?;
                if !control_block.verify_taproot_commitment(
                    &self.secp,
                    output_key,
                    Script::from_bytes(script),
                ) {
                    return Err(Invalid);
                }
                // Only tapscript leaves have rules we can check.
                if control_block.leaf_version != LeafVersion::TapScript {
                    return Ok(Verified::Skipped);
                }
                self.eval_script(tx, vin, prevout, prevouts)
            }
        }
    }

    /// Evaluates the script that the script pubkey of `prevout` is, or commits to.
    ///
    /// The caller must have checked that the script revealed by the input is the one committed to.
    /// A script that can't be expressed as miniscript is skipped.
    #[cfg(feature = "miniscript")]
    fn eval_script(
        &self,
        tx: &Transaction,
        vin: usize,
        prevout: &TxOut,
        prevouts: &Prevouts<&TxOut>,
    ) -> Result<Verified, UnverifiedReason> {
        use miniscript::interpreter::{Error, Interpreter};
        use UnverifiedReason::Invalid;

        let txin = &tx.input[vin];
        let interpreter = match Interpreter::from_txdata(
            &prevout.script_pubkey,
            &txin.script_sig,
            &txin.witness,
            txin.sequence,
            tx.lock_time,
        ) {
            Ok(interpreter) => interpreter,
            // The script is not miniscript: it can't be evaluated.
            Err(Error::Miniscript(_)) => return Ok(Verified::Skipped),
            Err(Error::TapAnnexUnsupported) => return Err(UnverifiedReason::Unsupported),
            Err(_) => return Err(Invalid),
        };
        // A taproot signature that commits to prevouts we don't know fails to verify. We can't
        // tell it apart from an invalid one.
        let failure = match prevouts {
            Prevouts::One(..) if prevout.script_pubkey.is_p2tr() => {
                UnverifiedReason::MissingPrevouts
            }
            _ => Invalid,
        };
        // The interpreter yields an error if a signature is invalid or if the script ends up
        // dissatisfied, so the input is satisfied iff no item is an error.
        for constraint in interpreter.iter(&self.secp, tx, vin, prevouts) {
            constraint.map_err(|_| failure)?;
        }
        Ok(Verified::Satisfied)
    }

    /// Scripts are not evaluated without the `miniscript` feature.
    #[cfg(not(feature = "miniscript"))]
    fn eval_script(
        &self,
        _tx: &Transaction,
        _vin: usize,
        _prevout: &TxOut,
        _prevouts: &Prevouts<&TxOut>,
    ) -> Result<Verified, UnverifiedReason> {
        Ok(Verified::Skipped)
    }
}

/// Checks that the witness script revealed by input `vin` of `tx` is the one committed to by the
/// P2WSH witness `program`.
///
/// `program` is the script pubkey, or the redeem script of a P2SH-P2WSH spend.
fn check_witness_script(
    program: &Script,
    tx: &Transaction,
    vin: usize,
) -> Result<(), UnverifiedReason> {
    let witness_script = tx.input[vin]
        .witness
        .last()
        .ok_or(UnverifiedReason::Invalid)?;
    // The program is `OP_0 <32-byte hash of the witness script>`.
    if program.as_bytes()[2..] != sha256::Hash::hash(witness_script).to_byte_array() {
        return Err(UnverifiedReason::Invalid);
    }
    Ok(())
}
