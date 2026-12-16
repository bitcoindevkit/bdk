#![cfg(all(feature = "sqlite-thin", feature = "rusqlite"))]
#[cfg(feature = "miniscript")]
use bdk_chain::keychain_txout;
use bdk_chain::{local_chain, tx_graph, Merge};
use bdk_testenv::persist_test_utils::*;
use core::fmt::Debug;
use sqlite_thin::Transaction;

/// A database written by one backend must load unchanged through the other.
#[test]
fn backends_share_one_database_format() {
    #[track_caller]
    fn assert_backends_agree<C>(
        changesets: impl IntoIterator<Item = C>,
        init_rusqlite: fn(&rusqlite::Transaction) -> rusqlite::Result<()>,
        from_rusqlite: fn(&rusqlite::Transaction) -> rusqlite::Result<C>,
        persist_rusqlite: fn(&C, &rusqlite::Transaction) -> rusqlite::Result<()>,
        init_thin: fn(&Transaction) -> sqlite_thin::Result<()>,
        from_thin: fn(&Transaction) -> sqlite_thin::Result<C>,
        persist_thin: fn(&C, &Transaction) -> sqlite_thin::Result<()>,
    ) where
        C: Debug + PartialEq + Default + Merge,
    {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("wallet.sqlite");
        let mut expected = C::default();
        let mut changesets = changesets.into_iter();
        let first = changesets.next().expect("at least one changeset");
        let rest = changesets.collect::<Vec<_>>();
        assert!(!rest.is_empty(), "need changesets for both backends");

        // Create and write with rusqlite.
        {
            let mut db = rusqlite::Connection::open(&path).unwrap();
            let db_tx = db.transaction().unwrap();
            init_rusqlite(&db_tx).unwrap();
            persist_rusqlite(&first, &db_tx).unwrap();
            db_tx.commit().unwrap();
            expected.merge(first);
        }

        // Read with sqlite-thin, then write more.
        {
            let mut db = sqlite_thin::Connection::open_file(&path).unwrap();
            let db_tx = db.transaction().unwrap();
            init_thin(&db_tx).unwrap();
            assert_eq!(from_thin(&db_tx).unwrap(), expected);
            for changeset in rest {
                persist_thin(&changeset, &db_tx).unwrap();
                expected.merge(changeset);
            }
            db_tx.commit().unwrap();
        }

        // Read everything back with rusqlite.
        {
            let mut db = rusqlite::Connection::open(&path).unwrap();
            let db_tx = db.transaction().unwrap();
            init_rusqlite(&db_tx).unwrap();
            assert_eq!(from_rusqlite(&db_tx).unwrap(), expected);
        }
    }

    assert_backends_agree(
        tx_graph_changesets(),
        tx_graph::ChangeSet::init_sqlite_tables,
        tx_graph::ChangeSet::from_sqlite,
        tx_graph::ChangeSet::persist_to_sqlite,
        tx_graph::ChangeSet::init_sqlite_thin_tables,
        tx_graph::ChangeSet::from_sqlite_thin,
        tx_graph::ChangeSet::persist_to_sqlite_thin,
    );
    #[cfg(feature = "miniscript")]
    assert_backends_agree(
        keychain_txout_changesets(),
        keychain_txout::ChangeSet::init_sqlite_tables,
        keychain_txout::ChangeSet::from_sqlite,
        keychain_txout::ChangeSet::persist_to_sqlite,
        keychain_txout::ChangeSet::init_sqlite_thin_tables,
        keychain_txout::ChangeSet::from_sqlite_thin,
        keychain_txout::ChangeSet::persist_to_sqlite_thin,
    );
    assert_backends_agree(
        local_chain_changesets(),
        local_chain::ChangeSet::init_sqlite_tables,
        local_chain::ChangeSet::from_sqlite,
        local_chain::ChangeSet::persist_to_sqlite,
        local_chain::ChangeSet::init_sqlite_thin_tables,
        local_chain::ChangeSet::from_sqlite_thin,
        local_chain::ChangeSet::persist_to_sqlite_thin,
    );
}
