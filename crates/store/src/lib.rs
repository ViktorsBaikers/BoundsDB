pub mod boot;
mod commit;
pub mod notice;
mod open;
mod replay;
pub mod root;
pub mod vfs;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use boundsdb_types::{DatabaseId, Error, ErrorCode, Revision, TransactionId, limits};
pub use notice::{Notice, NoticeKind};
#[doc(hidden)]
pub use open::doctor_step;
pub use root::{Root, Staged};
pub use vfs::{StdVfs, Vfs, VfsFile};

/// Store limits that tests may lower. A higher value is cut to the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreLimits {
    pub max_log_since_checkpoint: u64,
    pub max_store_bytes: u64,
    pub max_commits: u64,
}

impl Default for StoreLimits {
    fn default() -> StoreLimits {
        StoreLimits {
            max_log_since_checkpoint: limits::MAX_LOG_SINCE_CHECKPOINT,
            max_store_bytes: limits::MAX_STORE_BYTES,
            max_commits: limits::MAX_COMMITS,
        }
    }
}

impl StoreLimits {
    fn capped(self) -> StoreLimits {
        let max = StoreLimits::default();
        StoreLimits {
            max_log_since_checkpoint: self
                .max_log_since_checkpoint
                .min(max.max_log_since_checkpoint),
            max_store_bytes: self.max_store_bytes.min(max.max_store_bytes),
            max_commits: self.max_commits.min(max.max_commits),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Health {
    pub database: DatabaseId,
    pub format: &'static str,
    pub revision: Revision,
    pub checkpoint_revision: Revision,
    pub log_bytes: u64,
    pub tables: u64,
    pub notices: Vec<Notice>,
}

/// One open database directory. It holds the lock until it is dropped.
pub struct Store {
    // Held for the life of the store: dropping it releases the database.
    _lock: Box<dyn VfsFile>,
    vfs: Arc<dyn Vfs>,
    dir: PathBuf,
    limits: StoreLimits,
    database_id: DatabaseId,
    notices: Vec<Notice>,
    // Lock order: the writer mutex, then this lock. Readers only clone the root.
    current: RwLock<Arc<Root>>,
    writer: Mutex<commit::Writer>,
}

impl Store {
    fn new(
        vfs: Arc<dyn Vfs>,
        limits: StoreLimits,
        (lock, dir, mut opened): (Box<dyn VfsFile>, PathBuf, open::Opened),
    ) -> Store {
        let limits = limits.capped();
        opened.root.max_bytes = Some(limits.max_store_bytes);
        Store {
            _lock: lock,
            vfs,
            dir,
            limits,
            database_id: opened.database_id,
            notices: opened.notices,
            current: RwLock::new(Arc::new(opened.root)),
            writer: Mutex::new(opened.writer),
        }
    }

    pub fn init(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        limits: StoreLimits,
        database_id: DatabaseId,
    ) -> Result<Store, Error> {
        let opened = open::init(&*vfs, path, database_id, open::LOCK_WAIT)?;
        Ok(Store::new(vfs, limits, opened))
    }

    pub fn open(vfs: Arc<dyn Vfs>, path: &Path, limits: StoreLimits) -> Result<Store, Error> {
        let opened = open::open(&*vfs, path, limits.capped().max_store_bytes)?;
        Ok(Store::new(vfs, limits, opened))
    }

    /// The newest committed state. It never changes once returned.
    pub fn root(&self) -> Arc<Root> {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        current.clone()
    }

    /// The revision that committed `id`, if one did.
    pub fn committed(&self, id: TransactionId) -> Option<Revision> {
        self.writer().identities.get(&id).copied()
    }

    /// Writes the state at the newest revision so that opening replays less.
    pub fn checkpoint(&self) -> Result<Revision, Error> {
        let message = "a checkpoint is not supported yet";
        Err(Error::new(ErrorCode::Unsupported, message))
    }

    pub fn database_id(&self) -> DatabaseId {
        self.database_id
    }

    /// The notices of this open.
    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }

    pub fn status(&self) -> Health {
        let log_bytes = self.writer().log_end;
        let root = self.root();
        Health {
            database: self.database_id,
            format: "1.0",
            revision: root.revision(),
            checkpoint_revision: Revision(0),
            log_bytes,
            tables: root.catalog().tables().count() as u64,
            notices: self.notices.clone(),
        }
    }

    pub fn limits(&self) -> StoreLimits {
        self.limits
    }
}
