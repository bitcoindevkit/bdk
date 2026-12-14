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
//!   feature, the script must also be satisfied by the input, see below. If the satisfaction relies
//!   on a timelock, the timelock must also be met in the block following the chain tip: anyone who
//!   can sign for a timelocked spending path (e.g. the holder of a recovery key) could otherwise
//!   forge a spend before it is allowed. Time-based timelocks can't be checked, so such a spend is
//!   only canonical once it confirms.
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
//! Whether a transaction is final is not checked either: its `nLockTime`, and the relative
//! timelocks that BIP-68 gives to the `nSequence` of its inputs, are only checked for the inputs
//! whose script requires a timelock. A transaction that is validly signed but can't be mined yet
//! passes verification.
//!
//! # Floating outputs
//!
//! A previous output that is inserted on its own, rather than as part of its transaction (see
//! [`TxGraph::insert_txout`]), is not committed to by a txid: the graph trusts whoever provided
//! it. A chain source that provides a wrong previous output for an input we don't own can make a
//! valid transaction fail verification, until it confirms. It can't make a forged transaction pass:
//! the outputs we own come from full transactions, and their signatures still have to verify. This
//! gives a chain source no more power than it already has, as it can also claim that the
//! transaction left the mempool.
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
//! [`TxGraph::insert_txout`]: crate::TxGraph::insert_txout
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
use bitcoin::{
    absolute, ecdsa, relative, taproot, Amount, PublicKey, Script, ScriptBuf, Sequence,
    Transaction, TxOut, Txid,
};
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
    /// The input relies on a block-height timelock that is not met in the block following the
    /// chain tip, so the transaction can't be in a mempool yet.
    TimelockNotMet,
    /// The input relies on a timelock that can't be checked: it is time-based, or the height at
    /// which the output it spends was confirmed is not known precisely enough.
    ///
    /// Time-based timelocks are compared to the median time of past blocks, which is not
    /// available. Such a spend is only canonical once it confirms.
    TimelockUnverifiable,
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
            Self::TimelockNotMet => write!(f, "the timelock is not met"),
            Self::TimelockUnverifiable => write!(f, "the timelock can't be checked"),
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
#[non_exhaustive]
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

/// What is known about the height of the block that confirmed a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmationHeight {
    /// Confirmed at this height.
    Exact(u32),
    /// Confirmed at this height or lower.
    UpperBound(u32),
    /// Not confirmed.
    Unconfirmed,
    /// Nothing is known.
    Unknown,
}

/// The chain state that timelocks are checked against.
pub(crate) struct ChainContext<'a> {
    /// Height of the chain tip.
    pub tip_height: u32,
    /// Returns what is known about the confirmation height of a transaction.
    pub confirmation_height: &'a dyn Fn(Txid) -> ConfirmationHeight,
}

/// The outcome of verifying an input that did not fail.
#[derive(Debug, Clone, Copy)]
enum Verified {
    /// The input satisfies the script pubkey it spends, relying on these timelocks.
    Satisfied(UsedTimelocks),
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
    /// Timelocks are checked against `chain`. Without it, they are only checked against the
    /// fields of `tx`.
    ///
    /// On failure, returns the index of the first input that failed and the reason.
    pub fn verify<A>(
        &self,
        graph: &TxGraph<A>,
        tx: &Transaction,
        chain: Option<&ChainContext>,
    ) -> Result<(), (usize, UnverifiedReason)> {
        let prevouts = TxPrevouts::new(graph, tx);
        let mut cache = SighashCache::new(tx);

        for (vin, prevout) in prevouts.each.iter().enumerate() {
            let Some(prevout) = *prevout else { continue };
            let verified = self
                .verify_input(
                    tx,
                    &mut cache,
                    vin,
                    prevout,
                    &prevouts.for_sighash(vin, prevout),
                )
                .map_err(|reason| (vin, reason))?;
            if let (Verified::Satisfied(timelocks), Some(chain)) = (verified, chain) {
                check_timelocks(tx, vin, timelocks, chain).map_err(|reason| (vin, reason))?;
            }
        }

        Ok(())
    }

    /// Which inputs of `tx` are known to satisfy the script pubkey they spend, by input index.
    ///
    /// An input is `false` if it can't be told: if a previous output needed to verify it is not in
    /// `graph`, or if the script pubkey is of a kind that is not verified.
    pub fn satisfied_inputs<A>(&self, graph: &TxGraph<A>, tx: &Transaction) -> Vec<bool> {
        let prevouts = TxPrevouts::new(graph, tx);
        let mut cache = SighashCache::new(tx);
        prevouts
            .each
            .iter()
            .enumerate()
            .map(|(vin, prevout)| {
                prevout.is_some_and(|prevout| {
                    matches!(
                        self.verify_input(
                            tx,
                            &mut cache,
                            vin,
                            prevout,
                            &prevouts.for_sighash(vin, prevout)
                        ),
                        Ok(Verified::Satisfied(_))
                    )
                })
            })
            .collect()
    }

    /// Verifies that input `vin` of `tx` satisfies the script pubkey of `prevout`.
    ///
    /// `cache` must be the sighash cache of `tx`. It is shared by the inputs of `tx`, so that the
    /// parts of the sighash that are common to all of them are only computed once. Otherwise
    /// verifying a transaction would take time quadratic in its number of inputs.
    fn verify_input(
        &self,
        tx: &Transaction,
        cache: &mut SighashCache<&Transaction>,
        vin: usize,
        prevout: &TxOut,
        prevouts: &Prevouts<&TxOut>,
    ) -> Result<Verified, UnverifiedReason> {
        use UnverifiedReason::Invalid;
        let txin = &tx.input[vin];
        let spk = prevout.script_pubkey.as_script();

        if spk.is_p2pkh() {
            return self.verify_p2pkh(tx, cache, vin, spk);
        }

        if spk.is_p2sh() {
            // BIP-16: the `script_sig` only pushes data, and the last push is the redeem script.
            if !txin.script_sig.is_push_only() {
                return Err(Invalid);
            }
            // A redeem script pushed with a small number opcode (e.g. `OP_1` for the script
            // `0x01`) is valid by consensus, but is reported as invalid here. This fails closed:
            // such a script can only be a single byte, which is no script we would own.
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
                    return self.verify_p2wpkh(tx, cache, vin, redeem_script, prevout.value);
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
                return self.verify_p2wpkh(tx, cache, vin, spk, prevout.value);
            }
            if spk.is_p2wsh() {
                check_witness_script(spk, tx, vin)?;
                return self.eval_script(tx, vin, prevout, prevouts);
            }
            if spk.is_p2tr() {
                return self.verify_p2tr(tx, cache, vin, prevout, prevouts);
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
        cache: &SighashCache<&Transaction>,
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
        let sighash = cache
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
        cache: &mut SighashCache<&Transaction>,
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
        let sighash = cache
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
            .map(|_| Verified::Satisfied(UsedTimelocks::default()))
            .map_err(|_| UnverifiedReason::Invalid)
    }

    /// Verifies a P2TR spend.
    ///
    /// A key path spend is verified here. For a script path spend, the script must be committed to
    /// by the output key, and is then evaluated.
    fn verify_p2tr(
        &self,
        tx: &Transaction,
        cache: &mut SighashCache<&Transaction>,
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
                // The taproot part of `cache` is only filled from `Prevouts::All`, which is the
                // same for every input of `tx`, so it is never computed from the wrong prevouts.
                let sighash = cache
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
                    .map(|_| Verified::Satisfied(UsedTimelocks::default()))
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
        use miniscript::interpreter::{Error, Interpreter, SatisfiedConstraint};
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
        let mut timelocks = UsedTimelocks::default();
        for constraint in interpreter.iter(&self.secp, tx, vin, prevouts) {
            match constraint.map_err(|_| failure)? {
                SatisfiedConstraint::RelativeTimelock { .. } => timelocks.relative = true,
                SatisfiedConstraint::AbsoluteTimelock { .. } => timelocks.absolute = true,
                _ => {}
            }
        }
        Ok(Verified::Satisfied(timelocks))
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

/// The previous outputs of the inputs of a transaction that are in a [`TxGraph`].
struct TxPrevouts<'g> {
    /// The previous output of each input, if it is in the graph.
    each: Vec<Option<&'g TxOut>>,
    /// The previous outputs of all the inputs, if they are all in the graph.
    all: Option<Vec<&'g TxOut>>,
}

impl<'g> TxPrevouts<'g> {
    fn new<A>(graph: &'g TxGraph<A>, tx: &Transaction) -> Self {
        let each: Vec<Option<&TxOut>> = tx
            .input
            .iter()
            .map(|txin| graph.get_txout(txin.previous_output))
            .collect();
        let all = each.iter().copied().collect();
        Self { each, all }
    }

    /// The previous outputs to compute the sighash of input `vin`, which spends `prevout`.
    ///
    /// Taproot signatures commit to all the prevouts, except `SIGHASH_ANYONECANPAY` ones which
    /// only commit to the input's own. Legacy and segwit v0 signatures never commit to the `TxOut`s
    /// of other inputs. So all the prevouts are used if they are known, and otherwise taproot
    /// signatures that need them fail.
    fn for_sighash<'p>(&'p self, vin: usize, prevout: &'g TxOut) -> Prevouts<'p, &'g TxOut> {
        match &self.all {
            Some(all) => Prevouts::All(all),
            None => Prevouts::One(vin, prevout),
        }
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

/// The kinds of timelock that the satisfaction of an input relies on.
#[derive(Debug, Clone, Copy, Default)]
struct UsedTimelocks {
    /// `OP_CHECKSEQUENCEVERIFY`
    relative: bool,
    /// `OP_CHECKLOCKTIMEVERIFY`
    absolute: bool,
}

/// Checks that the timelocks used by input `vin` of `tx` are met in the block following the
/// chain tip.
///
/// The interpreter only compares the timelock of the script to the `nSequence` and `nLockTime`
/// fields of the transaction, which anyone who can sign for a timelocked spending path can
/// set. Here we check the rules that make those fields binding (BIP-65, BIP-68, BIP-112 and
/// BIP-113).
fn check_timelocks(
    tx: &Transaction,
    vin: usize,
    used: UsedTimelocks,
    chain: &ChainContext,
) -> Result<(), UnverifiedReason> {
    let txin = &tx.input[vin];
    // A transaction can be included in the next block if its timelocks are met at this height.
    let next_height = chain.tip_height.saturating_add(1);

    if used.absolute {
        // BIP-65: `nLockTime` is not enforced if the input is final.
        if txin.sequence == Sequence::MAX {
            return Err(UnverifiedReason::Invalid);
        }
        match tx.lock_time {
            absolute::LockTime::Blocks(height) => {
                if height.to_consensus_u32() >= next_height {
                    return Err(UnverifiedReason::TimelockNotMet);
                }
            }
            // BIP-113: compared to the median time of past blocks, which we don't have.
            absolute::LockTime::Seconds(_) => return Err(UnverifiedReason::TimelockUnverifiable),
        }
    }

    if used.relative {
        // BIP-68 and BIP-112: `nSequence` is only a relative timelock from version 2.
        //
        // The version is compared as an unsigned integer on purpose, as Bitcoin Core does: a
        // negative version is a large unsigned one, for which relative timelocks are enforced.
        if (tx.version.0 as u32) < 2 {
            return Err(UnverifiedReason::Invalid);
        }
        match txin.sequence.to_relative_lock_time() {
            Some(relative::LockTime::Blocks(blocks)) => {
                let blocks = u32::from(blocks.value());
                let is_met = |height: u32| height.saturating_add(blocks) <= next_height;
                match (chain.confirmation_height)(txin.previous_output.txid) {
                    ConfirmationHeight::Exact(height) if is_met(height) => {}
                    ConfirmationHeight::UpperBound(height) if is_met(height) => {}
                    ConfirmationHeight::Exact(_) | ConfirmationHeight::Unconfirmed => {
                        return Err(UnverifiedReason::TimelockNotMet)
                    }
                    ConfirmationHeight::UpperBound(_) | ConfirmationHeight::Unknown => {
                        return Err(UnverifiedReason::TimelockUnverifiable)
                    }
                }
            }
            // Compared to the median time of past blocks, which we don't have.
            Some(relative::LockTime::Time(_)) => {
                return Err(UnverifiedReason::TimelockUnverifiable)
            }
            // The interpreter fails `OP_CHECKSEQUENCEVERIFY` if `nSequence` disables it.
            None => return Err(UnverifiedReason::Invalid),
        }
    }

    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use bitcoin::{hashes::Hash, transaction::Version, OutPoint, TxIn};

    const TIP_HEIGHT: u32 = 100;
    const RELATIVE: UsedTimelocks = UsedTimelocks {
        relative: true,
        absolute: false,
    };
    const ABSOLUTE: UsedTimelocks = UsedTimelocks {
        relative: false,
        absolute: true,
    };

    /// Checks the timelocks of a transaction with one input, whose previous transaction has
    /// the given confirmation height.
    fn check(
        used: UsedTimelocks,
        version: Version,
        lock_time: absolute::LockTime,
        sequence: Sequence,
        confirmation_height: ConfirmationHeight,
    ) -> Result<(), UnverifiedReason> {
        let tx = Transaction {
            version,
            lock_time,
            input: alloc::vec![TxIn {
                previous_output: OutPoint::new(Txid::all_zeros(), 0),
                sequence,
                ..Default::default()
            }],
            output: Vec::new(),
        };
        let chain = ChainContext {
            tip_height: TIP_HEIGHT,
            confirmation_height: &|_| confirmation_height,
        };
        check_timelocks(&tx, 0, used, &chain)
    }

    fn check_relative(
        sequence: Sequence,
        confirmation_height: ConfirmationHeight,
    ) -> Result<(), UnverifiedReason> {
        check(
            RELATIVE,
            Version::TWO,
            absolute::LockTime::ZERO,
            sequence,
            confirmation_height,
        )
    }

    fn check_absolute(lock_time: absolute::LockTime) -> Result<(), UnverifiedReason> {
        check(
            ABSOLUTE,
            Version::TWO,
            lock_time,
            Sequence::ENABLE_LOCKTIME_NO_RBF,
            ConfirmationHeight::Unknown,
        )
    }

    #[test]
    fn unused_timelocks_are_not_checked() {
        // Not met, but the satisfaction doesn't rely on them.
        assert_eq!(
            check(
                UsedTimelocks::default(),
                Version::ONE,
                absolute::LockTime::from_consensus(1_700_000_000),
                Sequence::from_512_second_intervals(10),
                ConfirmationHeight::Unconfirmed,
            ),
            Ok(())
        );
    }

    #[test]
    fn relative_height_timelock() {
        use ConfirmationHeight::*;
        let sequence = Sequence::from_height(10);

        // A coin confirmed at height 91 can be spent in block 101, the one following the tip.
        assert_eq!(check_relative(sequence, Exact(91)), Ok(()));
        assert_eq!(
            check_relative(sequence, Exact(92)),
            Err(UnverifiedReason::TimelockNotMet)
        );
        // An upper bound is enough if it meets the timelock, as the coin is at least that old.
        assert_eq!(check_relative(sequence, UpperBound(91)), Ok(()));
        assert_eq!(
            check_relative(sequence, UpperBound(92)),
            Err(UnverifiedReason::TimelockUnverifiable)
        );
        assert_eq!(
            check_relative(sequence, Unconfirmed),
            Err(UnverifiedReason::TimelockNotMet)
        );
        assert_eq!(
            check_relative(sequence, Unknown),
            Err(UnverifiedReason::TimelockUnverifiable)
        );
    }

    #[test]
    fn relative_time_timelock_is_unverifiable() {
        assert_eq!(
            check_relative(
                Sequence::from_512_second_intervals(1),
                ConfirmationHeight::Exact(1)
            ),
            Err(UnverifiedReason::TimelockUnverifiable)
        );
    }

    #[test]
    fn relative_timelock_needs_version_2() {
        let check_version = |version| {
            check(
                RELATIVE,
                version,
                absolute::LockTime::ZERO,
                Sequence::from_height(10),
                ConfirmationHeight::Exact(1),
            )
        };
        assert_eq!(check_version(Version::ONE), Err(UnverifiedReason::Invalid));
        assert_eq!(check_version(Version::TWO), Ok(()));
        assert_eq!(check_version(Version(3)), Ok(()));
    }

    #[test]
    fn relative_timelock_must_be_enabled() {
        assert_eq!(
            check_relative(Sequence::MAX, ConfirmationHeight::Exact(1)),
            Err(UnverifiedReason::Invalid)
        );
    }

    #[test]
    fn absolute_height_timelock() {
        let height = |height| absolute::LockTime::from_height(height).unwrap();
        // A tx with `nLockTime` 100 can be included in block 101, the one following the tip.
        assert_eq!(check_absolute(height(TIP_HEIGHT)), Ok(()));
        assert_eq!(
            check_absolute(height(TIP_HEIGHT + 1)),
            Err(UnverifiedReason::TimelockNotMet)
        );
    }

    #[test]
    fn absolute_time_timelock_is_unverifiable() {
        assert_eq!(
            check_absolute(absolute::LockTime::from_consensus(1_700_000_000)),
            Err(UnverifiedReason::TimelockUnverifiable)
        );
    }

    #[test]
    fn absolute_timelock_needs_non_final_input() {
        assert_eq!(
            check(
                ABSOLUTE,
                Version::TWO,
                absolute::LockTime::from_height(TIP_HEIGHT).unwrap(),
                Sequence::MAX,
                ConfirmationHeight::Unknown,
            ),
            Err(UnverifiedReason::Invalid)
        );
    }
}
