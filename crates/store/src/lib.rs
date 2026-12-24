#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod boot;
mod checkpoint;
mod commit;
mod fence;
mod grant;
mod init;
mod judge;
pub mod notice;
mod open;
mod pin;
mod replay;
mod retention;
pub mod root;
mod settled;
#[cfg(any(test, feature = "fault-injection"))]
pub mod sim;
#[cfg(target_os = "linux")]
mod syncfs;
mod verify;
mod version;
pub mod vfs;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use boundsdb_types::{DatabaseId, Error, ErrorCode, Revision, TransactionId, limits};
#[doc(hidden)]
pub use commit::duplicate_transaction;
#[doc(hidden)]
pub use init::doctor_step;
pub use notice::{Notice, NoticeKind};
pub use pin::{Hold, Pin, PinKind, Pins};
pub use retention::{Blocked, BlockedKind, Compaction, Preview};
pub use root::{Committed, Root, Staged};
pub use version::{Change, Changes, RowGroup, Rows, Scan, Version, project};
pub use vfs::{Identity, OwnerMode, StdVfs, Vfs, VfsFile};

/// Store limits that tests may lower. A higher value is cut to the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreLimits {
    /// Bytes of log after a checkpoint, at most `limits::MAX_LOG_SINCE_CHECKPOINT`.
    pub max_log_since_checkpoint: u64,
    /// Bytes of memory charged, at most `limits::MAX_HELD_BYTES`.
    pub max_store_bytes: u64,
    /// Commits, at most `limits::MAX_COMMITS`.
    pub max_commits: u64,
}

impl Default for StoreLimits {
    fn default() -> StoreLimits {
        StoreLimits {
            max_log_since_checkpoint: limits::MAX_LOG_SINCE_CHECKPOINT,
            max_store_bytes: limits::MAX_HELD_BYTES,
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

/// Limits of the history features, which tests may lower. A higher value is cut to the
/// limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    /// Rows of one group of a data file.
    pub group_rows: usize,
    /// Groups of one data file.
    pub segment_groups: usize,
    /// Encoded live rows in files, at most `limits::MAX_STORE_BYTES`.
    pub max_data_bytes: u64,
    /// At most `limits::CHECKPOINT_AFTER_BYTES`.
    pub checkpoint_after_bytes: u64,
    /// At most `limits::CHECKPOINT_AFTER_CHARGE`.
    pub checkpoint_after_charge: u64,
    /// At most `limits::MAX_WORK_BYTES`.
    pub max_work_bytes: u64,
    /// At most `limits::MAX_CATALOG_BYTES`.
    pub max_catalog_bytes: u64,
    /// At most `limits::MAX_FILES`.
    pub max_files: u64,
    /// At most `limits::MAX_CATALOG_CHANGES`.
    pub max_catalog_changes: u64,
    /// Per table, at most `limits::MAX_INDEXES`.
    pub max_indexes: usize,
    /// At most `limits::MAX_VIEWS`.
    pub max_views: usize,
    /// At most `limits::MAX_PINS`.
    pub max_pins: usize,
    /// Per grant, at most `limits::MAX_DEPENDENCIES`.
    pub max_dependencies: usize,
    /// At most `limits::MAX_GRANT_BYTES`.
    pub max_grant_bytes: u64,
    /// At most `limits::MAX_GRANTS`.
    pub max_grants: usize,
    /// At most `limits::MAX_SOURCES`.
    pub max_sources: usize,
    /// At most `limits::MAX_OPEN_FILES`.
    pub max_open_files: usize,
    /// At most `limits::FILES_NOTICE`.
    pub files_notice: u64,
}

impl Default for HistoryLimits {
    fn default() -> HistoryLimits {
        HistoryLimits {
            group_rows: 65_536,
            segment_groups: 64,
            max_data_bytes: limits::MAX_STORE_BYTES,
            checkpoint_after_bytes: limits::CHECKPOINT_AFTER_BYTES,
            checkpoint_after_charge: limits::CHECKPOINT_AFTER_CHARGE,
            max_work_bytes: limits::MAX_WORK_BYTES,
            max_catalog_bytes: limits::MAX_CATALOG_BYTES,
            max_files: limits::MAX_FILES,
            max_catalog_changes: limits::MAX_CATALOG_CHANGES,
            max_indexes: limits::MAX_INDEXES,
            max_views: limits::MAX_VIEWS,
            max_pins: limits::MAX_PINS,
            max_dependencies: limits::MAX_DEPENDENCIES,
            max_grant_bytes: limits::MAX_GRANT_BYTES,
            max_grants: limits::MAX_GRANTS,
            max_sources: limits::MAX_SOURCES,
            max_open_files: limits::MAX_OPEN_FILES,
            files_notice: limits::FILES_NOTICE,
        }
    }
}

impl HistoryLimits {
    fn capped(self) -> HistoryLimits {
        let max = HistoryLimits::default();
        HistoryLimits {
            group_rows: self.group_rows.clamp(1, max.group_rows),
            segment_groups: self.segment_groups.clamp(1, max.segment_groups),
            max_data_bytes: self.max_data_bytes.min(max.max_data_bytes),
            checkpoint_after_bytes: self.checkpoint_after_bytes.min(max.checkpoint_after_bytes),
            checkpoint_after_charge: self
                .checkpoint_after_charge
                .min(max.checkpoint_after_charge),
            max_work_bytes: self.max_work_bytes.min(max.max_work_bytes),
            max_catalog_bytes: self.max_catalog_bytes.min(max.max_catalog_bytes),
            max_files: self.max_files.min(max.max_files),
            max_catalog_changes: self.max_catalog_changes.min(max.max_catalog_changes),
            max_indexes: self.max_indexes.min(max.max_indexes),
            max_views: self.max_views.min(max.max_views),
            max_pins: self.max_pins.min(max.max_pins),
            max_dependencies: self.max_dependencies.min(max.max_dependencies),
            max_grant_bytes: self.max_grant_bytes.min(max.max_grant_bytes),
            max_grants: self.max_grants.min(max.max_grants),
            max_sources: self.max_sources.min(max.max_sources),
            max_open_files: self.max_open_files.clamp(1, max.max_open_files),
            files_notice: self.files_notice.min(max.files_notice),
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

/// The files of an open database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Storage {
    /// The newest committed revision.
    pub revision: Revision,
    /// The revision of the newest checkpoint.
    pub checkpoint_revision: Revision,
    /// How many checkpoints the current one followed.
    pub generation: u64,
    /// Data files; there are none before the first one is written.
    pub files: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Log segments.
    pub log_segments: u64,
    /// Bytes of the commit log up to the end of the newest commit.
    pub log_bytes: u64,
}

/// One open database directory. It holds the lock until it is dropped.
pub struct Store {
    /// The [`vfs::Guard`], which holds `LOCK`: dropping it releases the database.
    vfs: Arc<vfs::Guard<Arc<dyn Vfs>>>,
    dir: PathBuf,
    limits: StoreLimits,
    database_id: DatabaseId,
    notices: Vec<Notice>,
    /// The same and `FORMAT_UPGRADED`, once this handle has turned the store into 1.1.
    upgrade_notices: OnceLock<Vec<Notice>>,
    /// Every stored notice; this handle adds none after it opened.
    stored: Vec<Notice>,
    // Lock order: the writer mutex, then this lock. Readers only clone the root.
    current: RwLock<Arc<Root>>,
    writer: Mutex<commit::Writer>,
    pins: Pins,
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
        opened.root.log = Some(Arc::new(replay::LogSource {
            vfs: vfs.clone(),
            dir: dir.clone(),
            database_id: opened.database_id,
        }));
        Store {
            vfs,
            dir,
            limits,
            database_id: opened.database_id,
            notices: opened.found,
            upgrade_notices: OnceLock::new(),
            stored: opened.stored,
            current: RwLock::new(Arc::new(opened.root)),
            writer: Mutex::new(opened.writer),
            pins: Pins::default(),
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
        // No build writes more than twice the limit, and a lowered one is not compared.
        let (held, opened) = open::open(&*vfs, path, replay::loaded_bound())?;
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

    /// The notices of this open, then `FORMAT_UPGRADED` once this handle has turned a
    /// store above revision 0 into format 1.1.
    pub fn notices(&self) -> &[Notice] {
        self.upgrade_notices.get().unwrap_or(&self.notices)
    }

    pub(crate) fn upgraded(&self) {
        let revision = self.root().revision();
        // A store at revision 0 came from `init` and holds nothing.
        if revision.0 > 0 {
            self.upgrade_notices.get_or_init(|| {
                let notice = Notice {
                    kind: NoticeKind::FormatUpgraded,
                    slot: 0,
                    revision,
                    offset: 0,
                    length: 0,
                };
                let found = self.notices.iter().copied();
                found.chain([notice]).collect()
            });
        }
    }

    /// Lowers the limits of the history features, for tests.
    #[doc(hidden)]
    pub fn with_history_limits(self, limits: HistoryLimits) -> Store {
        let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
        Arc::make_mut(&mut current).limits = Arc::new(limits.capped());
        drop(current);
        self
    }

    /// Makes room for the rows of a new transaction. There is nothing to do until a
    /// checkpoint takes rows out of memory.
    pub fn make_room(&self) -> Result<(), Error> {
        Ok(())
    }

    pub fn status(&self) -> Health {
        // The root is taken under the guard, so no commit comes between the two.
        let (log_bytes, checkpoint_revision, history, root) = {
            let writer = self.writer();
            let (end, checkpoint) = (writer.log_end, writer.checkpoint_revision);
            (end, checkpoint, writer.history, self.root())
        };
        Health {
            database: self.database_id,
            format: if history { "1.1" } else { "1.0" },
            revision: root.revision(),
            checkpoint_revision,
            log_bytes,
            tables: root.catalog().tables().count() as u64,
            notices: self.stored.clone(),
        }
    }

    /// The pins of this handle.
    pub fn pins(&self) -> &Pins {
        &self.pins
    }

    pub fn storage(&self) -> Storage {
        let writer = self.writer();
        Storage {
            revision: self.root().revision(),
            checkpoint_revision: writer.checkpoint_revision,
            generation: writer.generation,
            files: 0,
            bytes: 0,
            log_segments: 1,
            log_bytes: writer.log_end,
        }
    }

    pub fn limits(&self) -> StoreLimits {
        self.limits
    }
}
