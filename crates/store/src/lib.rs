#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod boot;
mod checkpoint;
mod commit;
mod init;
mod judge;
pub mod notice;
mod open;
mod replay;
pub mod root;
mod settled;
#[cfg(any(test, feature = "fault-injection"))]
pub mod sim;
#[cfg(target_os = "linux")]
mod syncfs;
pub mod vfs;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use boundsdb_types::{DatabaseId, Error, ErrorCode, Revision, TransactionId, limits};
#[doc(hidden)]
pub use commit::duplicate_transaction;
#[doc(hidden)]
pub use init::doctor_step;
pub use notice::{Notice, NoticeKind};
pub use root::{Root, Staged};
pub use vfs::{Identity, OwnerMode, StdVfs, Vfs, VfsFile};

/// Store limits that tests may lower. A higher value is cut to the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreLimits {
    /// Bytes of log after a checkpoint, at most `limits::MAX_LOG_SINCE_CHECKPOINT`.
    pub max_log_since_checkpoint: u64,
    /// Bytes of memory charged, at most `limits::MAX_STORE_BYTES`.
    pub max_store_bytes: u64,
    /// Commits, at most `limits::MAX_COMMITS`.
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

/// The state of an open database at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Health {
    /// The identity of the database.
    pub database: DatabaseId,
    /// The version of the file format.
    pub format: &'static str,
    /// The newest committed revision.
    pub revision: Revision,
    /// The revision of the newest checkpoint; an open replays the commits after it.
    pub checkpoint_revision: Revision,
    /// Bytes of the commit log up to the end of the newest commit.
    pub log_bytes: u64,
    /// How many tables there are.
    pub tables: u64,
    /// What opening found, now and earlier.
    pub notices: Vec<Notice>,
}

/// One open database directory. It holds the lock until it is dropped.
pub struct Store {
    /// The [`vfs::Guard`], which holds `LOCK`: dropping it releases the database.
    vfs: Arc<vfs::Guard<Arc<dyn Vfs>>>,
    dir: PathBuf,
    limits: StoreLimits,
    database_id: DatabaseId,
    notices: Vec<Notice>,
    /// Every stored notice; this handle adds none after it opened.
    stored: Vec<Notice>,
    // Lock order: the writer mutex, then this lock. Readers only clone the root.
    current: RwLock<Arc<Root>>,
    writer: Mutex<commit::Writer>,
}

/// What an open store uses in place of the file system.
fn guarded(vfs: Arc<dyn Vfs>, held: vfs::Held) -> Arc<vfs::Guard<Arc<dyn Vfs>>> {
    Arc::new(vfs::Guard { vfs, held })
}

/// A store that committed or made a checkpoint renews the note for what it
/// wrote, before its lock is released; one that stopped writes after a failure,
/// other than an append that was cut off again, or that handled a file in place
/// on a full disk, does not.
impl Drop for Store {
    fn drop(&mut self) {
        // A panic during a commit leaves its outcome unknown.
        let Ok(writer) = self.writer.get_mut() else {
            return;
        };
        let stopped = writer.read_only && !writer.cut_back;
        if stopped || writer.in_place || writer.wrote.is_empty() {
            return;
        }
        let mut renew: Vec<&str> = writer.wrote.iter().map(String::as_str).collect();
        // The place last: see `settled::now`.
        renew.sort_by_key(|&name| name == settled::PLACE);
        let kept = [writer.generation, writer.generation.saturating_sub(1)].map(checkpoint::name);
        let retain =
            |name: &str| !open::is_checkpoint_name(name) || kept.iter().any(|kept| kept == name);
        // Without the note the next open only does more.
        let _ = settled::write(&*self.vfs, &self.dir, None, &renew, retain, false);
    }
}

impl Store {
    fn new(
        vfs: Arc<vfs::Guard<Arc<dyn Vfs>>>,
        limits: StoreLimits,
        (dir, mut opened): (PathBuf, open::Opened),
    ) -> Store {
        let limits = limits.capped();
        opened.root.max_bytes = Some(limits.max_store_bytes);
        Store {
            vfs,
            dir,
            limits,
            database_id: opened.database_id,
            notices: opened.found,
            stored: opened.stored,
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
        let (held, opened) = init::init(&*vfs, path, database_id, init::LOCK_WAIT)?;
        let (lock, dir) = (held.lock.clone(), held.dir.clone());
        let vfs = guarded(vfs, held);
        settled::first(&*vfs, &*lock, &dir)?;
        Ok(Store::new(vfs, limits, (dir, opened)))
    }

    pub fn open(vfs: Arc<dyn Vfs>, path: &Path, limits: StoreLimits) -> Result<Store, Error> {
        let (held, opened) = open::open(&*vfs, path, limits.capped().max_store_bytes)?;
        let dir = held.dir.clone();
        let vfs = guarded(vfs, held);
        Ok(Store::new(vfs, limits, (dir, opened)))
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

    /// The revision that committed `id`. After a commit that failed once its
    /// write had begun, its identity is `COMMIT_UNKNOWN`, never "not committed".
    pub fn transaction_status(&self, id: TransactionId) -> Result<Option<Revision>, Error> {
        let writer = self.writer();
        if writer.uncertain == Some(id) {
            let message = format!(
                "the commit of {id} may or may not be durable; reopen and look it up again"
            );
            let mut error = Error::new(ErrorCode::CommitUnknown, message);
            error.transaction = Some(id);
            return Err(error);
        }
        Ok(writer.identities.get(&id).copied())
    }

    pub fn database_id(&self) -> DatabaseId {
        self.database_id
    }

    /// The notices of this open.
    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }

    pub fn status(&self) -> Health {
        // The root is taken under the guard, so no commit comes between the two.
        let (log_bytes, checkpoint_revision, root) = {
            let writer = self.writer();
            (writer.log_end, writer.checkpoint_revision, self.root())
        };
        Health {
            database: self.database_id,
            format: "1.0",
            revision: root.revision(),
            checkpoint_revision,
            log_bytes,
            tables: root.catalog().tables().count() as u64,
            notices: self.stored.clone(),
        }
    }

    pub fn limits(&self) -> StoreLimits {
        self.limits
    }
}
