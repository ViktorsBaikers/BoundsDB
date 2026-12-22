use std::path::Path;
use std::sync::Arc;

use boundsdb_store::{Health, StdVfs, Store, StoreLimits};
use boundsdb_types::{DatabaseId, Error};

/// An open database. It holds the directory until it is dropped.
pub struct Database {
    store: Store,
}

impl Database {
    pub fn init(path: &Path) -> Result<Database, Error> {
        let store = Store::init(
            Arc::new(StdVfs),
            path,
            StoreLimits::default(),
            DatabaseId::random(),
        )?;
        Ok(Database { store })
    }

    pub fn open(path: &Path) -> Result<Database, Error> {
        let store = Store::open(Arc::new(StdVfs), path, StoreLimits::default())?;
        Ok(Database { store })
    }

    pub fn health(&self) -> Health {
        self.store.status()
    }

    #[cfg(feature = "fault-injection")]
    pub fn init_with(
        path: &Path,
        vfs: Arc<dyn boundsdb_store::Vfs>,
        limits: StoreLimits,
        database_id: DatabaseId,
    ) -> Result<Database, Error> {
        let store = Store::init(vfs, path, limits, database_id)?;
        Ok(Database { store })
    }

    #[cfg(feature = "fault-injection")]
    pub fn open_with(
        path: &Path,
        vfs: Arc<dyn boundsdb_store::Vfs>,
        limits: StoreLimits,
    ) -> Result<Database, Error> {
        let store = Store::open(vfs, path, limits)?;
        Ok(Database { store })
    }
}
