#![cfg(feature = "sqlite-thin")]
#[cfg(feature = "miniscript")]
use bdk_chain::keychain_txout;
use bdk_chain::{local_chain, tx_graph, Merge};
use bdk_testenv::persist_test_utils::*;
use core::fmt::Debug;
use sqlite_thin::Transaction;

#[test]
fn changesets_are_persisted() {
    #[track_caller]
    fn assert_sqlite_persists<C>(
        changesets: &[C],
        init_tables: fn(&Transaction) -> sqlite_thin::Result<()>,
        from_sqlite_thin: fn(&Transaction) -> sqlite_thin::Result<C>,
        persist_to_sqlite_thin: fn(&C, &Transaction) -> sqlite_thin::Result<()>,
    ) where
        C: Debug + PartialEq + Default + Merge + Clone,
    {
        let temp_dir = tempfile::tempdir().unwrap();
        assert_persist_changesets(
            || {
                let mut db =
                    sqlite_thin::Connection::open_file(temp_dir.path().join("wallet.sqlite"))?;
                let db_tx = db.transaction()?;
                init_tables(&db_tx)?;
                db_tx.commit()?;
                Ok(db)
            },
            |db| {
                let db_tx = db.transaction()?;
                Ok(from_sqlite_thin(&db_tx)?)
            },
            |db, changeset| {
                let db_tx = db.transaction()?;
                persist_to_sqlite_thin(changeset, &db_tx)?;
                db_tx.commit()?;
                Ok(())
            },
            changesets,
        );
    }

    assert_sqlite_persists(
        &tx_graph_changesets(),
        tx_graph::ChangeSet::init_sqlite_thin_tables,
        tx_graph::ChangeSet::from_sqlite_thin,
        tx_graph::ChangeSet::persist_to_sqlite_thin,
    );
    #[cfg(feature = "miniscript")]
    assert_sqlite_persists(
        &keychain_txout_changesets(),
        keychain_txout::ChangeSet::init_sqlite_thin_tables,
        keychain_txout::ChangeSet::from_sqlite_thin,
        keychain_txout::ChangeSet::persist_to_sqlite_thin,
    );
    assert_sqlite_persists(
        &local_chain_changesets(),
        local_chain::ChangeSet::init_sqlite_thin_tables,
        local_chain::ChangeSet::from_sqlite_thin,
        local_chain::ChangeSet::persist_to_sqlite_thin,
    );
}

/// A database written by one backend must load unchanged through the other.
#[cfg(feature = "rusqlite")]
#[test]
fn backends_share_one_database_format() {
    type ChangeSet = tx_graph::ChangeSet<bdk_chain::ConfirmationBlockTime>;

    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("wallet.sqlite");
    let mut expected = ChangeSet::default();
    let mut changesets = tx_graph_changesets().into_iter();
    let first = changesets.next().expect("at least one changeset");
    let rest = changesets.collect::<Vec<_>>();
    assert!(!rest.is_empty(), "need changesets for both backends");

    // Create and write with rusqlite.
    {
        let mut db = rusqlite::Connection::open(&path).unwrap();
        let db_tx = db.transaction().unwrap();
        ChangeSet::init_sqlite_tables(&db_tx).unwrap();
        first.persist_to_sqlite(&db_tx).unwrap();
        db_tx.commit().unwrap();
        expected.merge(first);
    }

    // Read with sqlite-thin, then write more.
    {
        let mut db = sqlite_thin::Connection::open_file(&path).unwrap();
        let db_tx = db.transaction().unwrap();
        ChangeSet::init_sqlite_thin_tables(&db_tx).unwrap();
        assert_eq!(ChangeSet::from_sqlite_thin(&db_tx).unwrap(), expected);
        for changeset in rest {
            changeset.persist_to_sqlite_thin(&db_tx).unwrap();
            expected.merge(changeset);
        }
        db_tx.commit().unwrap();
    }

    // Read everything back with rusqlite.
    {
        let mut db = rusqlite::Connection::open(&path).unwrap();
        let db_tx = db.transaction().unwrap();
        ChangeSet::init_sqlite_tables(&db_tx).unwrap();
        assert_eq!(ChangeSet::from_sqlite(&db_tx).unwrap(), expected);
    }
}
