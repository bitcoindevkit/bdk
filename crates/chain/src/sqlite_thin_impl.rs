//! Support for persisting `bdk_chain` structures to SQLite using [`sqlite_thin`].
//!
//! The database layout is the same as the `rusqlite` backend's, so either backend can open a
//! database written by the other.

use crate::*;
// `sqlite_common.rs` is written against `sql` (as `super::sql`); this picks the crate it uses here.
use sqlite_thin as sql;

// Also compiled by `rusqlite_impl`, against `rusqlite`.
#[allow(clippy::duplicate_mod)]
#[path = "sqlite_common.rs"]
mod common;

pub use crate::sqlite_schema::SCHEMAS_TABLE_NAME;
pub use common::migrate_schema;

impl tx_graph::ChangeSet<ConfirmationBlockTime> {
    /// Initialize sqlite tables.
    pub fn init_sqlite_thin_tables(db_tx: &sqlite_thin::Transaction) -> sqlite_thin::Result<()> {
        common::tx_graph_init(db_tx)
    }

    /// Construct a [`TxGraph`] from an sqlite database.
    ///
    /// Remember to call [`Self::init_sqlite_thin_tables`] beforehand.
    pub fn from_sqlite_thin(db_tx: &sqlite_thin::Transaction) -> sqlite_thin::Result<Self> {
        common::tx_graph_load(db_tx)
    }

    /// Persist `changeset` to the sqlite database.
    ///
    /// Remember to call [`Self::init_sqlite_thin_tables`] beforehand.
    pub fn persist_to_sqlite_thin(
        &self,
        db_tx: &sqlite_thin::Transaction,
    ) -> sqlite_thin::Result<()> {
        common::tx_graph_persist(self, db_tx)
    }
}

impl local_chain::ChangeSet {
    /// Initialize sqlite tables for persisting [`local_chain::LocalChain`].
    pub fn init_sqlite_thin_tables(db_tx: &sqlite_thin::Transaction) -> sqlite_thin::Result<()> {
        common::local_chain_init(db_tx)
    }

    /// Construct a [`LocalChain`](local_chain::LocalChain) from sqlite database.
    ///
    /// Remember to call [`Self::init_sqlite_thin_tables`] beforehand.
    pub fn from_sqlite_thin(db_tx: &sqlite_thin::Transaction) -> sqlite_thin::Result<Self> {
        common::local_chain_load(db_tx)
    }

    /// Persist `changeset` to the sqlite database.
    ///
    /// Remember to call [`Self::init_sqlite_thin_tables`] beforehand.
    pub fn persist_to_sqlite_thin(
        &self,
        db_tx: &sqlite_thin::Transaction,
    ) -> sqlite_thin::Result<()> {
        common::local_chain_persist(self, db_tx)
    }
}

#[cfg(feature = "miniscript")]
impl keychain_txout::ChangeSet {
    /// Initialize sqlite tables for persisting
    /// [`KeychainTxOutIndex`](keychain_txout::KeychainTxOutIndex).
    pub fn init_sqlite_thin_tables(db_tx: &sqlite_thin::Transaction) -> sqlite_thin::Result<()> {
        common::keychain_txout_init(db_tx)
    }

    /// Construct [`KeychainTxOutIndex`](keychain_txout::KeychainTxOutIndex) from sqlite database
    /// and given parameters.
    ///
    /// Remember to call [`Self::init_sqlite_thin_tables`] beforehand.
    pub fn from_sqlite_thin(db_tx: &sqlite_thin::Transaction) -> sqlite_thin::Result<Self> {
        common::keychain_txout_load(db_tx)
    }

    /// Persist `changeset` to the sqlite database.
    ///
    /// Remember to call [`Self::init_sqlite_thin_tables`] beforehand.
    pub fn persist_to_sqlite_thin(
        &self,
        db_tx: &sqlite_thin::Transaction,
    ) -> sqlite_thin::Result<()> {
        common::keychain_txout_persist(self, db_tx)
    }
}
