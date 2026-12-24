use std::path::Path;
use std::sync::Arc;

use boundsdb_binder::QueryPlan;
use boundsdb_catalog::Catalog;
use boundsdb_store::{Health, Notice, Root, RowGroup, StdVfs, Storage, Store, StoreLimits};
use boundsdb_types::{DatabaseId, Error, ErrorCode, FieldId, Revision, Row, TransactionId, Value};

use crate::Session;
use crate::session::scope;

/// An open database. It holds the directory until it is dropped.
pub struct Database {
    pub(crate) store: Store,
    /// Unique to this open, because a copied directory shares the database ID.
    pub(crate) open: u64,
}

/// What a session reads: the newest revision, its own draft or an old snapshot.
pub(crate) struct View<'a> {
    pub root: &'a Root,
    pub catalog: &'a Catalog,
    /// The revision that scans read; a draft stands one above `revision`.
    pub at: Revision,
    pub revision: Revision,
    pub uncommitted: bool,
}

impl<'a> View<'a> {
    pub fn current(root: &'a Root) -> View<'a> {
        View {
            root,
            catalog: root.catalog(),
            at: root.head(),
            revision: root.revision(),
            uncommitted: false,
        }
    }

    /// Every row group of the table that `query` scans, with the columns of this view.
    pub fn groups(
        &self,
        query: &QueryPlan,
        fields: &[FieldId],
        params: &[Value],
    ) -> Result<Vec<RowGroup>, Error> {
        let table = self.catalog.table(query.table);
        let table =
            table.ok_or_else(|| Error::new(ErrorCode::UnknownTable, "the table is gone"))?;
        let bounds = boundsdb_binder::access::path(query, params);
        let mut scan = self.root.scan(query.table, self.at, fields, &bounds);
        let mut groups = Vec::new();
        while let Some(mut group) = scan.next_group()? {
            group.project(table);
            groups.push(group);
        }
        Ok(groups)
    }
}

pub(crate) fn rows(groups: &[RowGroup]) -> impl Iterator<Item = Row<'_>> {
    groups
        .iter()
        .flat_map(|group| group.rows().map(|(_, row)| row))
}

impl Database {
    fn new(store: Store) -> Database {
        Database {
            store,
            open: scope(),
        }
    }

    /// Creates a database in a directory that is absent or empty.
    /// The crate's [Durability](crate#durability) section says what a power loss
    /// can still remove.
    pub fn init(path: &Path) -> Result<Database, Error> {
        let store = Store::init(
            Arc::new(StdVfs),
            path,
            StoreLimits::default(),
            DatabaseId::random(),
        )?;
        Ok(Database::new(store))
    }

    /// Opens a database for reading and writing. Only one process holds it.
    /// The crate's [Durability](crate#durability) section says what a power loss
    /// can still remove.
    pub fn open(path: &Path) -> Result<Database, Error> {
        let store = Store::open(Arc::new(StdVfs), path, StoreLimits::default())?;
        Ok(Database::new(store))
    }

    /// What opening found that the user should know.
    pub fn notices(&self) -> &[Notice] {
        self.store.notices()
    }

    /// The newest committed revision.
    pub fn revision(&self) -> Revision {
        self.store.root().revision()
    }

    /// A session, which holds at most one transaction.
    pub fn session(&self) -> Session<'_> {
        Session::new(self)
    }

    /// The identity, format and size of the database.
    pub fn health(&self) -> Health {
        self.store.status()
    }

    /// The revision that committed `id`, or `None` when it is not committed.
    ///
    /// After a commit of `id` failed once its write had begun, this handle
    /// cannot tell and returns `COMMIT_UNKNOWN`: reopen and look it up again.
    pub fn transaction_status(&self, id: TransactionId) -> Result<Option<Revision>, Error> {
        self.store.transaction_status(id)
    }

    /// Writes the state at the newest revision so that opening replays less.
    /// This upgrades a 1.0 store to format 1.1.
    ///
    /// After an `IO_ERROR`, the message either says that every reported commit
    /// is saved in the directory, or says what to do, because a database that
    /// was moved, replaced or removed can lack some.
    pub fn checkpoint(&self) -> Result<Revision, Error> {
        self.store.checkpoint()
    }

    /// The files of the database.
    pub fn storage(&self) -> Storage {
        self.store.storage()
    }

    /// Writes a checkpoint and releases the database. A database that stopped
    /// writes is only released, and so is a 1.0 store that this handle did not
    /// write, which stays 1.0.
    ///
    /// An `IO_ERROR` from here is about the checkpoint alone; what it says of
    /// reported commits is as for [`Database::checkpoint`].
    pub fn close(self) -> Result<(), Error> {
        match self.store.close_checkpoint() {
            Err(error) if error.code == ErrorCode::ReadOnly => Ok(()),
            written => written.map(drop),
        }
    }

    /// `init` over a given file system, with lowered limits and a fixed identity.
    #[cfg(feature = "fault-injection")]
    pub fn init_with(
        path: &Path,
        vfs: Arc<dyn boundsdb_store::Vfs>,
        limits: StoreLimits,
        database_id: DatabaseId,
    ) -> Result<Database, Error> {
        let store = Store::init(vfs, path, limits, database_id)?;
        Ok(Database::new(store))
    }

    /// `open` over a given file system, with lowered limits.
    #[cfg(feature = "fault-injection")]
    pub fn open_with(
        path: &Path,
        vfs: Arc<dyn boundsdb_store::Vfs>,
        limits: StoreLimits,
    ) -> Result<Database, Error> {
        let store = Store::open(vfs, path, limits)?;
        Ok(Database::new(store))
    }

    /// `init_with` with lowered limits of the history features.
    #[cfg(feature = "fault-injection")]
    pub fn init_history(
        path: &Path,
        vfs: Arc<dyn boundsdb_store::Vfs>,
        limits: StoreLimits,
        history: boundsdb_store::HistoryLimits,
        database_id: DatabaseId,
    ) -> Result<Database, Error> {
        let store = Store::init(vfs, path, limits, database_id)?;
        Ok(Database::new(store.with_history_limits(history)))
    }

    /// `open_with` with lowered limits of the history features.
    #[cfg(feature = "fault-injection")]
    pub fn open_history(
        path: &Path,
        vfs: Arc<dyn boundsdb_store::Vfs>,
        limits: StoreLimits,
        history: boundsdb_store::HistoryLimits,
    ) -> Result<Database, Error> {
        let store = Store::open(vfs, path, limits)?;
        Ok(Database::new(store.with_history_limits(history)))
    }

    /// How many stored rows have been read since the database was opened.
    #[cfg(feature = "fault-injection")]
    pub fn rows_read(&self) -> u64 {
        self.store.root().rows_read()
    }

    /// How many rows reads have rebuilt with other columns since the database was opened.
    #[cfg(feature = "fault-injection")]
    pub fn rows_converted(&self) -> u64 {
        self.store.root().rows_converted()
    }

    /// The held charge of the newest revision.
    #[cfg(feature = "fault-injection")]
    pub fn held_bytes(&self) -> u64 {
        self.store.root().bytes()
    }

    /// The highest held charge that the open reached while it applied the log.
    #[cfg(feature = "fault-injection")]
    pub fn peak_held_bytes(&self) -> u64 {
        self.store.root().peak_bytes()
    }
}
