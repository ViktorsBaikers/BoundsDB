pub mod boot;
pub mod notice;
mod open;
pub mod vfs;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use boundsdb_types::{DatabaseId, Error, Revision, limits};
pub use notice::{Notice, NoticeKind};
#[doc(hidden)]
pub use open::doctor_step;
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

pub struct Store {
    // Held for the life of the store: dropping it releases the database.
    _lock: Box<dyn VfsFile>,
    _vfs: Arc<dyn Vfs>,
    _dir: PathBuf,
    limits: StoreLimits,
    health: Health,
}

impl Store {
    pub fn init(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        limits: StoreLimits,
        database_id: DatabaseId,
    ) -> Result<Store, Error> {
        let (lock, dir, health) = open::init(&*vfs, path, database_id, open::LOCK_WAIT)?;
        Ok(Store {
            _lock: lock,
            _vfs: vfs,
            _dir: dir,
            limits: limits.capped(),
            health,
        })
    }

    pub fn open(vfs: Arc<dyn Vfs>, path: &Path, limits: StoreLimits) -> Result<Store, Error> {
        let (lock, dir, health) = open::open(&*vfs, path)?;
        Ok(Store {
            _lock: lock,
            _vfs: vfs,
            _dir: dir,
            limits: limits.capped(),
            health,
        })
    }

    pub fn status(&self) -> Health {
        self.health.clone()
    }

    pub fn limits(&self) -> StoreLimits {
        self.limits
    }
}
