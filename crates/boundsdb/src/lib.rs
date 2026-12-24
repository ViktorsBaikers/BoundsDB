//! An embeddable database whose every commit publishes one revision.
//!
//! A process that writes past its file size limit is killed by `SIGXFSZ` unless
//! it ignores that signal. A host that sets such a limit should ignore it, so
//! that the write fails with an error instead.
//!
//! # Durability
//!
//! ## What survives
//!
//! An acknowledged commit survives the end of the process and a power loss on
//! Linux, on a local file system that renames files atomically, such as ext4 or
//! XFS, on a disk that keeps what it reported as synced. BoundsDB assumes of the
//! disk that a power loss during a write leaves the other bytes of that sector
//! intact, and of the file system that after it failed to save its metadata it
//! saves nothing more until it is mounted again. macOS and Windows builds
//! compile, but their durability is not verified.
//!
//! ## Copies and backups
//!
//! A database that was just copied, restored or moved is saved where it stands
//! by the first [`Database::open`] that returns without an error, also in a
//! container; from then on it survives a power loss. That first open of a copy,
//! also in each new container from an image, writes every file again and waits
//! until the file system has saved what all programs wrote to it;
//! [`Database::init`] waits for that too. The first [`Database::open`] after a
//! move, after a failed checkpoint, or after a kill or a power loss that
//! follows a checkpoint, can also wait until the file system has saved what all
//! programs wrote to it. Keep the original, or a backup, until
//! [`Database::open`] has opened the copy without an error: when saving failed,
//! the copy can be damaged, and then it has to be made again. A copy of a whole
//! disk, partition or image file is not recognised as a copy: whoever makes it
//! has to see that it is saved, for example with `sync` on the machine that
//! holds the image. The note `settled` in the database directory records what
//! was saved there; it counts only where it was written. After a kill, Ctrl-C
//! or a power loss the next open copies the whole log once, and also each
//! checkpoint that was written after the database was last saved here. After a
//! failure that stopped writes, the next open can copy the whole log. Where
//! times are kept in whole seconds, nearly every open does. Copy the directory
//! only while no handle has the database open. When the directory is moved,
//! replaced or removed while it is open, writes are refused with
//! [`ErrorCode::IoError`], except on Windows and while `mv` still copies the
//! directory to another file system: move it only while no handle has it open.
//! A commit during that `mv`, or closing or dropping the `Database` during it,
//! can leave the moved database incomplete or [`ErrorCode::Corrupt`], and `mv`
//! has then removed the original: look up there the identity of each commit
//! made since that `mv` began, and restore a backup if it does not open. A
//! restored copy lacks what was committed after it was made: look up there the
//! identity of each of those commits and run again what is missing. A hard-link
//! copy, as `cp -al` makes, shares its files with the database until
//! [`Database::open`] has opened one of the two without an error: until then it
//! is no backup. `LOCK` stays shared for good, so only one of the two can ever
//! be open at a time; a copy with `cp -a` has its own. After a hard-link copy
//! was made or removed, the next [`Database::open`] of either of the two, the
//! original included, writes the files again and can wait until the file system
//! has saved what all programs wrote to it. Make a hard-link copy only while no
//! handle has the database open. A handle kept on one blocks the other for as
//! long as it lives.
//!
//! ## A full disk
//!
//! To save a file, an open writes a second copy of it, so it needs that much
//! free space, also below a file-size limit, until the copy replaces the old
//! file. A database that was saved here and whose last handle was closed or
//! dropped opens on a disk without any free block, also after its own load
//! filled it, on ext4 or XFS with their defaults. That holds only when no hard
//! link to its files was made or removed since. A database that shares its
//! blocks with a copy, as `cp` makes them by default on XFS and btrfs, needs
//! free blocks for every write, so it can refuse to open on a full disk until
//! space is freed; `cp --reflink=never` avoids that. After a kill, a power
//! loss, a failed sync, or a handle that already ran on the full disk without
//! room to save the files again, it needs a few free blocks; beside a damaged
//! record it can need the size of the log. A database whose `LOCK` was changed
//! since it was saved, for example by `chown`, or because a hard-link copy was
//! made or removed, counts as not saved here: it needs room for its largest
//! file. Each such refusal is [`ErrorCode::IoError`] and names the bytes that
//! are needed. On a disk that is too full to save a file again, every open that
//! has to save it fills the remaining free space for a moment and frees it
//! again, so other programs can fail to write then; free space before you open
//! it again. When a commit fails on a full disk, free space, drop the handle,
//! then open the database again with [`Database::open`] and look the identity
//! up with [`Database::transaction_status`]; run the statements again, under
//! that identity, only when it is not committed.
//!
//! ## When saving fails
//!
//! When `init` or an open cannot save the database, it returns
//! [`ErrorCode::IoError`] and no handle. Do what the message says, then call it
//! again: an open saves the files once more. A file system that failed to save
//! its metadata has to be mounted again first, or the call fails again. After a
//! failed `init`, use a path that does not exist yet.
//!
//! ## Not covered
//!
//! Network file systems; FAT, exFAT, ext2 and ext4 without a journal; an
//! overlay mounted `volatile`; on FUSE and eCryptfs, the directories above the
//! one that holds the database directory, and the entry of the database
//! directory itself when its parent refuses the sync or cannot be read; file
//! systems in memory; mounts without write barriers; shared folders of virtual
//! machines; a disk that does not keep what it reported as synced; another
//! program that changes the files of a database while it is open; on a full
//! disk, files that were restored one by one over a database without its
//! `LOCK`; a directory that is moved, replaced or removed in the instant of a
//! check of an open database, or between it and the call before or after it; a
//! symbolic link in the path that was just made or changed; macOS and Windows.
//! After a power loss, a directory that was renamed just before can be back
//! under its old name, with the whole database in it. A frontier record damaged
//! on the disk, a commit whose log sync failed, and a power loss before the
//! next open of the database has returned can together leave it
//! [`ErrorCode::Corrupt`]. On a file system that keeps times in whole seconds,
//! a clock that is set back can hide a change, not only one by another program.
//!
//! ## The directory
//!
//! The database directory belongs to the database: put no files of your own in
//! it, because [`Database::open`] removes or overwrites `tmp-boot`,
//! `tmp-notices`, `tmp-frontier`, `tmp-checkpoint`, `tmp-log`, `tmp-data`,
//! `tmp-backup`, `settled` and `settled-files`, and removes each file named
//! `checkpoint-` and 16 hex digits, and each unnamed `data-` and `log-` file,
//! that it does not use. When a file is replaced, its owner, group and mode are
//! kept as far as the user of the process may set them; access control lists
//! are not kept. A file that had one loses it, and its group then gets the
//! rights of the mask of the list, so check the mode of the group after the
//! first open; a default list of the directory applies to replaced files. To
//! give other users access, use the mode and the group, or the permissions of
//! the directory. When the path, or a directory above it, is a symbolic link,
//! `init` and an open work where the link leads.
//!
//! # Format
//!
//! [`Database::init`] writes format 1.0. The first durable write turns a
//! database into format 1.1, which builds of the first release refuse; the
//! calls that do say so. There is no way back.
//!
//! # Example
//!
//! Load a table under an identity that was recorded first, compare two rules,
//! and after reopening look the identity up, which is how a host learns whether
//! a commit that was not answered took place.
//!
//! ```
//! use boundsdb::{Comparison, Database, ErrorCode, Value};
//!
//! # fn main() -> Result<(), boundsdb::Error> {
//! let name = format!("boundsdb-example-{}", std::process::id());
//! let path = std::env::temp_dir().join(name);
//! let database = Database::init(&path)?;
//! let mut session = database.session();
//! session.execute("CREATE TABLE usage (units BIGINT NOT NULL)", &[])?;
//! // Record it before any write.
//! let id = session.next_transaction_id();
//! session.begin(Some(id))?;
//! let mut rows = [220, 600].into_iter().map(|u| vec![Value::BigInt(u)]);
//! session.load("usage", &["units"], &mut rows)?;
//! let revision = session.commit()?;
//! let result = database.compare(&Comparison {
//!     table: "usage",
//!     baseline: "units",
//!     candidate: "units * 2",
//!     filter: None,
//! })?;
//! assert_eq!(result.difference, Value::HugeInt(820));
//! drop(session);
//! database.close()?;
//!
//! // Recovery: a revision means the load is stored. `None` means it is not,
//! // and it can be run again under the same identity.
//! let database = Database::open(&path)?;
//! assert_eq!(database.transaction_status(id)?, Some(revision));
//! let again = database.session().begin(Some(id));
//! assert_eq!(again.map_err(|e| e.code), Err(ErrorCode::DuplicateTransaction));
//! database.close()?;
//! std::fs::remove_dir_all(&path).expect("remove the example database");
//! # Ok(())
//! # }
//! ```

#![deny(missing_docs)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod access;
mod backup;
mod catalog;
mod compare;
mod database;
mod dml;
mod evolve;
mod grant;
mod index;
mod load;
mod maintain;
mod pins;
mod prepared;
mod reader;
mod session;
mod snapshot;
mod view;

pub use access::Access;
pub use backup::{Backup, Check, Repair, Repairable};
#[doc(hidden)]
pub use boundsdb_store::doctor_step;
pub use boundsdb_store::{
    Blocked, BlockedKind, Compaction, Health, Notice, NoticeKind, Pin, PinKind, Preview, Storage,
};
#[cfg(feature = "fault-injection")]
pub use boundsdb_store::{HistoryLimits, Identity, OwnerMode, StoreLimits, Vfs, VfsFile};
pub use boundsdb_syntax::{Piece, Splitter};
pub use boundsdb_types::{
    Column, ConstraintId, DataType, DatabaseId, Dependency, Error, ErrorCode, Fence, FenceReason,
    FieldId, Grant, GrantId, GrantStatus, Outbox, OutboxEntry, PinId, PreviewId, Retention,
    Revision, Span, TableId, TransactionId, Value, limits,
};
pub use catalog::{
    CatalogView, CheckView, ColumnView, IndexView, KeyView, TableView, ViewDefinition,
};
pub use compare::{Comparison, ComparisonResult};
pub use database::Database;
pub use prepared::{Prepared, StatementKind};
pub use reader::Reader;
pub use session::{Outcome, Rows, Session};
pub use snapshot::{Snapshot, SnapshotKind};
