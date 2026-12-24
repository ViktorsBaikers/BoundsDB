//! Backups, their check and repair.

use std::path::Path;

use boundsdb_store::{Blocked, Notice};
use boundsdb_types::{DatabaseId, Error, Retention, Revision};

use crate::Database;
use crate::dml::unsupported;

/// A completed backup.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Backup {
    /// The identity of the database.
    pub database: DatabaseId,
    /// The revision that the copy holds.
    pub revision: Revision,
    /// Data files of the copy.
    pub files: u64,
    /// Their bytes.
    pub bytes: u64,
    /// What the user should know.
    pub notices: Vec<Notice>,
}

/// What a check of every stored byte found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Check {
    /// The version of the file format.
    pub format: &'static str,
    /// The newest committed revision.
    pub revision: Revision,
    /// The revision of the newest checkpoint.
    pub checkpoint_revision: Revision,
    /// How many checkpoints the current one followed.
    pub generation: u64,
    /// Data files.
    pub files: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Bytes of the commit log.
    pub log_bytes: u64,
    /// Which backups a repair can use, if any.
    pub repairable: Option<Repairable>,
    /// The retention limit.
    pub retention: Retention,
    /// What keeps bytes that a compaction would reclaim.
    pub blocked: Vec<Blocked>,
    /// Derived files that are damaged and can be built again.
    pub derived_invalid: u64,
    /// What the user should know.
    pub notices: Vec<Notice>,
}

/// A repair needs a backup of `backup_revision`, or of any revision from
/// `log_from - 1` on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Repairable {
    /// The revision of the newest recorded backup.
    pub backup_revision: Revision,
    /// The first revision that the log holds.
    pub log_from: Revision,
    /// The newest revision.
    pub to: Revision,
}

/// A repaired copy.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Repair {
    /// The identity of the database.
    pub database: DatabaseId,
    /// The revision that the new copy holds.
    pub revision: Revision,
    /// Data files of the new copy.
    pub files: u64,
    /// Their bytes.
    pub bytes: u64,
    /// What the user should know.
    pub notices: Vec<Notice>,
}

impl Database {
    /// Copies the database to an absent or empty directory. This upgrades a 1.0
    /// store to format 1.1, which the copy has too.
    pub fn backup(&self, _destination: &Path) -> Result<Backup, Error> {
        Err(unsupported("a backup"))
    }

    /// Reads every stored byte.
    pub fn check(&self) -> Result<Check, Error> {
        Err(unsupported("check"))
    }

    /// Rebuilds `new` from a backup and the log of a damaged database, and
    /// changes neither. `new` is in format 1.1.
    pub fn repair(_damaged: &Path, _copy: &Path, _new: &Path) -> Result<Repair, Error> {
        Err(unsupported("repair"))
    }
}
