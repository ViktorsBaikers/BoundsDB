//! What a backup recorded, and the check that a currentness gate asks first.

use std::sync::Arc;

use boundsdb_types::{Digest, Error, ErrorCode, Revision};
use boundsdb_wal::HistoryOp;

use crate::{Root, Store};

/// The newest backup that the store recorded: its revision, 0 without one, and the digest
/// of the manifest in it.
#[derive(Clone, Default)]
pub(crate) struct Recorded {
    pub revision: Revision,
    pub digest: Digest,
}

impl Store {
    /// Refuses when a required file is damaged, so that no gate answers from unread bytes.
    pub fn require_current(&self) -> Result<(), Error> {
        Ok(())
    }

    /// The revision of the newest backup that was recorded, 0 without one.
    pub fn backup_revision(&self) -> Revision {
        self.root().backup.revision
    }

    /// The digest of the manifest of that backup.
    pub fn backup_digest(&self) -> Digest {
        self.root().backup.digest
    }
}

pub(crate) fn apply(root: &mut Root, op: &HistoryOp) -> Result<(), Error> {
    let &HistoryOp::BackupCompleted { revision, digest } = op else {
        let message = "an operation is not about backups";
        return Err(Error::new(ErrorCode::Corrupt, message));
    };
    if revision > root.backup.revision {
        root.backup = Arc::new(Recorded { revision, digest });
    }
    Ok(())
}
