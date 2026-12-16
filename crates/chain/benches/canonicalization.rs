use bdk_chain::{keychain_txout::KeychainTxOutIndex, local_chain::LocalChain, IndexedTxGraph};
use bdk_core::{BlockId, CheckPoint};
use bdk_core::{ConfirmationBlockTime, TxUpdate};
use bdk_testenv::hash;
use bitcoin::{
    absolute, constants, hashes::Hash, key::Secp256k1, transaction, Amount, BlockHash, Network,
    OutPoint, ScriptBuf, Transaction, TxIn, TxOut,
};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use miniscript::{Descriptor, DescriptorPublicKey};
use std::sync::Arc;

// Helpers to sign transactions, shared with the tests.
#[path = "../tests/common/test_wallet.rs"]
mod test_wallet;
use test_wallet::{owner_key, owner_master, psbt_for, sign_psbt};

type Keychain = ();
type KeychainTxGraph = IndexedTxGraph<ConfirmationBlockTime, KeychainTxOutIndex<Keychain>>;

/// New tx guaranteed to have at least one output
fn new_tx(lt: u32) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::from_consensus(lt),
        input: vec![],
        output: vec![TxOut::NULL],
    }
}

fn spk_at_index(txout_index: &KeychainTxOutIndex<Keychain>, index: u32) -> ScriptBuf {
    txout_index
        .get_descriptor(())
        .unwrap()
        .at_derivation_index(index)
        .unwrap()
        .script_pubkey()
}

fn genesis_block_id() -> BlockId {
    BlockId {
        height: 0,
        hash: constants::genesis_block(Network::Regtest).block_hash(),
    }
}

fn tip_block_id() -> BlockId {
    BlockId {
        height: 100,
        hash: BlockHash::all_zeros(),
    }
}

/// Add ancestor tx confirmed at `block_id` with `locktime` (used for uniqueness).
/// The transaction always pays 1 BTC to SPK 0.
fn add_ancestor_tx(graph: &mut KeychainTxGraph, block_id: BlockId, locktime: u32) -> OutPoint {
    let spk_0 = spk_at_index(&graph.index, 0);
    let tx = Transaction {
        input: vec![TxIn {
            previous_output: OutPoint::new(hash!("bogus"), locktime),
            ..Default::default()
        }],
        output: vec![TxOut {
            value: Amount::ONE_BTC,
            script_pubkey: spk_0,
        }],
        ..new_tx(locktime)
    };
    let txid = tx.compute_txid();
    let _ = graph.insert_tx(tx);
    let _ = graph.insert_anchor(
        txid,
        ConfirmationBlockTime {
            block_id,
            confirmation_time: 100,
        },
    );
    OutPoint { txid, vout: 0 }
}

/// Signs the inputs of `tx` that spend outputs owned by the indexer of `graph`.
///
/// Unconfirmed transactions are only canonical if their inputs verify.
fn sign(graph: &KeychainTxGraph, tx: Transaction) -> Transaction {
    sign_psbt(psbt_for(graph, tx, &[]), &[owner_master()])
}

fn setup<F: Fn(&mut KeychainTxGraph, &LocalChain)>(f: F) -> (KeychainTxGraph, LocalChain) {
    setup_with_descriptor(&format!("tr({})", owner_key(0)), f)
}

/// Sets up a graph that tracks `descriptor`, whose keys must be derived from [`owner_master`] so
/// that transactions can be signed.
fn setup_with_descriptor<F: Fn(&mut KeychainTxGraph, &LocalChain)>(
    descriptor: &str,
    f: F,
) -> (KeychainTxGraph, LocalChain) {
    let cp = CheckPoint::from_blocks(
        [genesis_block_id(), tip_block_id()]
            .into_iter()
            .map(|block_id| (block_id.height, block_id.hash)),
    )
    .expect("blocks must be chronological");
    let chain = LocalChain::from_tip(cp).unwrap();

    let (desc, _) =
        <Descriptor<DescriptorPublicKey>>::parse_descriptor(&Secp256k1::new(), descriptor).unwrap();
    let mut index = KeychainTxOutIndex::new(10, true);
    index.insert_descriptor((), desc).unwrap();
    let mut tx_graph = KeychainTxGraph::new(index);

    f(&mut tx_graph, &chain);
    (tx_graph, chain)
}

fn run_list_canonical_txs(tx_graph: &KeychainTxGraph, chain: &LocalChain, exp_txs: usize) {
    let view = chain.canonical_view(tx_graph.graph(), chain.tip().block_id(), Default::default());
    let txs = view.txs();
    assert_eq!(txs.count(), exp_txs);
}

fn run_filter_chain_txouts(tx_graph: &KeychainTxGraph, chain: &LocalChain, exp_txos: usize) {
    let view = chain.canonical_view(tx_graph.graph(), chain.tip().block_id(), Default::default());
    let utxos = view.filter_outpoints(tx_graph.index.outpoints().clone());
    assert_eq!(utxos.count(), exp_txos);
}

fn run_filter_chain_unspents(tx_graph: &KeychainTxGraph, chain: &LocalChain, exp_utxos: usize) {
    let view = chain.canonical_view(tx_graph.graph(), chain.tip().block_id(), Default::default());
    let utxos = view.filter_unspent_outpoints(tx_graph.index.outpoints().clone());
    assert_eq!(utxos.count(), exp_utxos);
}

pub fn many_conflicting_unconfirmed(c: &mut Criterion) {
    const CONFLICTING_TX_COUNT: u32 = 2100;
    let (tx_graph, chain) = std::hint::black_box(setup(|tx_graph, _chain| {
        let previous_output = add_ancestor_tx(tx_graph, tip_block_id(), 0);
        // Create conflicting txs that spend from `previous_output`.
        let spk_1 = spk_at_index(&tx_graph.index, 1);
        for i in 1..=CONFLICTING_TX_COUNT {
            let tx = Transaction {
                input: vec![TxIn {
                    previous_output,
                    ..Default::default()
                }],
                output: vec![TxOut {
                    value: Amount::ONE_BTC - Amount::from_sat(i as u64 * 10),
                    script_pubkey: spk_1.clone(),
                }],
                ..new_tx(i)
            };
            let tx = sign(tx_graph, tx);
            let mut update = TxUpdate::default();
            update.seen_ats = [(tx.compute_txid(), i as u64)].into();
            update.txs = vec![Arc::new(tx)];
            let _ = tx_graph.apply_update(update);
        }
    }));
    c.bench_function("many_conflicting_unconfirmed::list_canonical_txs", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_list_canonical_txs(&tx_graph, &chain, 2))
    });
    c.bench_function("many_conflicting_unconfirmed::filter_chain_txouts", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_filter_chain_txouts(&tx_graph, &chain, 2))
    });
    c.bench_function("many_conflicting_unconfirmed::filter_chain_unspents", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_filter_chain_unspents(&tx_graph, &chain, 1))
    });
}

pub fn many_chained_unconfirmed(c: &mut Criterion) {
    const TX_CHAIN_COUNT: u32 = 2100;
    let (tx_graph, chain) = std::hint::black_box(setup(|tx_graph, _chain| {
        let mut previous_output = add_ancestor_tx(tx_graph, tip_block_id(), 0);
        // Create a chain of unconfirmed txs where each subsequent tx spends the output of the
        // previous one.
        for i in 0..TX_CHAIN_COUNT {
            // Create tx.
            let tx = Transaction {
                input: vec![TxIn {
                    previous_output,
                    ..Default::default()
                }],
                ..new_tx(i)
            };
            // Only the first tx spends an owned output, the others spend `TxOut::NULL`.
            let tx = sign(tx_graph, tx);
            let txid = tx.compute_txid();
            let mut update = TxUpdate::default();
            update.seen_ats = [(txid, i as u64)].into();
            update.txs = vec![Arc::new(tx)];
            let _ = tx_graph.apply_update(update);
            // Store the next prevout.
            previous_output = OutPoint::new(txid, 0);
        }
    }));
    c.bench_function("many_chained_unconfirmed::list_canonical_txs", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_list_canonical_txs(&tx_graph, &chain, 2101))
    });
    c.bench_function("many_chained_unconfirmed::filter_chain_txouts", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_filter_chain_txouts(&tx_graph, &chain, 1))
    });
    c.bench_function("many_chained_unconfirmed::filter_chain_unspents", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_filter_chain_unspents(&tx_graph, &chain, 0))
    });
}

pub fn nested_conflicts(c: &mut Criterion) {
    const CONFLICTS_PER_OUTPUT: usize = 3;
    const GRAPH_DEPTH: usize = 7;
    let (tx_graph, chain) = std::hint::black_box(setup(|tx_graph, _chain| {
        let mut prev_ops = core::iter::once(add_ancestor_tx(tx_graph, tip_block_id(), 0))
            .collect::<Vec<OutPoint>>();
        for depth in 1..GRAPH_DEPTH {
            for previous_output in core::mem::take(&mut prev_ops) {
                for conflict_i in 1..=CONFLICTS_PER_OUTPUT {
                    let mut last_seen = depth * conflict_i;
                    if last_seen % 2 == 0 {
                        last_seen /= 2;
                    }
                    let ((_, script_pubkey), _) = tx_graph.index.next_unused_spk(()).unwrap();
                    let value =
                        Amount::ONE_BTC - Amount::from_sat(depth as u64 * 200 - conflict_i as u64);
                    let tx = Transaction {
                        input: vec![TxIn {
                            previous_output,
                            ..Default::default()
                        }],
                        output: vec![TxOut {
                            value,
                            script_pubkey,
                        }],
                        ..new_tx(conflict_i as _)
                    };
                    let tx = sign(tx_graph, tx);
                    let txid = tx.compute_txid();
                    prev_ops.push(OutPoint::new(txid, 0));
                    let _ = tx_graph.insert_seen_at(txid, last_seen as _);
                    let _ = tx_graph.insert_tx(tx);
                }
            }
        }
    }));
    c.bench_function("nested_conflicts_unconfirmed::list_canonical_txs", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_list_canonical_txs(&tx_graph, &chain, GRAPH_DEPTH))
    });
    c.bench_function("nested_conflicts_unconfirmed::filter_chain_txouts", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_filter_chain_txouts(&tx_graph, &chain, GRAPH_DEPTH))
    });
    c.bench_function("nested_conflicts_unconfirmed::filter_chain_unspents", {
        let (tx_graph, chain) = (tx_graph.clone(), chain.clone());
        move |b| b.iter(|| run_filter_chain_unspents(&tx_graph, &chain, 1))
    });
}

/// Canonicalization verifies the inputs of unconfirmed transactions. This measures its cost for
/// unconfirmed transactions that don't conflict, by number of transactions and of inputs, for key
/// spends of taproot and segwit v0 outputs.
pub fn verify_unconfirmed_inputs(c: &mut Criterion) {
    let mut group = c.benchmark_group("verify_unconfirmed_inputs");
    for kind in ["tr", "wpkh"] {
        for (tx_count, input_count) in [(100, 1), (10, 100), (1, 1000)] {
            let descriptor = format!("{kind}({})", owner_key(0));
            let (tx_graph, chain) =
                std::hint::black_box(setup_with_descriptor(&descriptor, |tx_graph, _chain| {
                    let spk_1 = spk_at_index(&tx_graph.index, 1);
                    for tx_i in 0..tx_count {
                        let input = (0..input_count)
                            .map(|input_i| TxIn {
                                previous_output: add_ancestor_tx(
                                    tx_graph,
                                    tip_block_id(),
                                    tx_i * input_count + input_i,
                                ),
                                ..Default::default()
                            })
                            .collect();
                        let tx = Transaction {
                            input,
                            output: vec![TxOut {
                                value: Amount::ONE_BTC,
                                script_pubkey: spk_1.clone(),
                            }],
                            ..new_tx(tx_i)
                        };
                        let tx = sign(tx_graph, tx);
                        let mut update = TxUpdate::default();
                        update.seen_ats = [(tx.compute_txid(), tx_i as u64)].into();
                        update.txs = vec![Arc::new(tx)];
                        let _ = tx_graph.apply_update(update);
                    }
                }));
            // Every funding tx and every unconfirmed tx is canonical.
            let exp_txs = (tx_count * input_count + tx_count) as usize;
            group.bench_function(
                BenchmarkId::new(kind, format!("{tx_count}tx×{input_count}in")),
                |b| b.iter(|| run_list_canonical_txs(&tx_graph, &chain, exp_txs)),
            );
        }
    }
    group.finish();
}

criterion_group!(
    benches,
    many_conflicting_unconfirmed,
    many_chained_unconfirmed,
    nested_conflicts,
    verify_unconfirmed_inputs,
);
criterion_main!(benches);
