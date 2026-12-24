use std::path::Path;
use std::sync::Arc;

use boundsdb_store::{Health, Notice, StdVfs, Store, StoreLimits};
use boundsdb_types::{DatabaseId, Error, ErrorCode, Revision, TransactionId};

use crate::Session;
use crate::session::scope;

/// An open database. It holds the directory until it is dropped.
pub struct Database {
    pub(crate) store: Store,
    /// Unique to this open, because a copied directory shares the database ID.
    pub(crate) open: u64,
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
    ///
    /// After an `IO_ERROR`, the message either says that every reported commit
    /// is saved in the directory, or says what to do, because a database that
    /// was moved, replaced or removed can lack some.
    pub fn checkpoint(&self) -> Result<Revision, Error> {
        self.store.checkpoint()
    }

    /// Writes a checkpoint and releases the database. A database that stopped
    /// writes is only released.
    ///
    /// An `IO_ERROR` from here is about the checkpoint alone; what it says of
    /// reported commits is as for [`Database::checkpoint`].
    pub fn close(self) -> Result<(), Error> {
        match self.store.checkpoint() {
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

    /// How many stored rows have been read since the database was opened.
    #[cfg(feature = "fault-injection")]
    pub fn rows_read(&self) -> u64 {
        self.store.root().rows_read()
    }
}
