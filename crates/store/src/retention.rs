//! Which revisions are kept, and what a compaction removed.

use std::sync::Arc;
use std::time::Duration;

use boundsdb_types::{Error, ErrorCode, PinId, PreviewId, Revision};
use boundsdb_wal::HistoryOp;

use crate::{Notice, Root};

/// First and last revision of each range.
type Ranges = Vec<(Revision, Revision)>;

#[derive(Clone, Default)]
pub(crate) struct Policy {
    /// 0 means no such limit.
    pub revisions: u64,
    /// In microseconds; 0 means no such limit.
    pub age: u64,
    /// The preview that a compaction may still use.
    pub preview: Option<(PreviewId, Revision, Ranges)>,
    pub removed: Ranges,
}

/// What a compaction would remove.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Preview {
    pub id: PreviewId,
    pub revision: Revision,
    pub revisions: Option<u64>,
    pub age: Option<Duration>,
    /// First and last revision of each range.
    pub ranges: Vec<(Revision, Revision)>,
    pub bytes: u64,
    pub notices: Vec<Notice>,
}

/// What keeps bytes that a compaction would otherwise reclaim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockedKind {
    Session,
    Reader,
    Backup,
    Held,
    /// Log that waits for a first backup.
    LogWithoutBackup,
    /// Log since the newest backup.
    LogSinceBackup,
}

impl BlockedKind {
    /// The name in output.
    pub fn as_str(self) -> &'static str {
        match self {
            BlockedKind::Session => "session",
            BlockedKind::Reader => "reader",
            BlockedKind::Backup => "backup",
            BlockedKind::Held => "held",
            BlockedKind::LogWithoutBackup => "log_without_backup",
            BlockedKind::LogSinceBackup => "log_since_backup",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Blocked {
    pub kind: BlockedKind,
    pub pin: Option<PinId>,
    pub revision: Revision,
    pub bytes: u64,
}

/// What a compaction did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Compaction {
    pub revision: Revision,
    pub removed: Vec<(Revision, Revision)>,
    pub skipped: Vec<(Revision, Revision)>,
    pub files_written: u64,
    pub files_removed: u64,
    pub bytes_reclaimed: u64,
    pub log_bytes: u64,
    pub blocked: Vec<Blocked>,
    pub grants_released: u64,
}

pub(crate) fn apply(root: &mut Root, op: &HistoryOp) -> Result<(), Error> {
    let held = Arc::make_mut(&mut root.retention);
    let before = held.preview.as_ref().map_or(0, |(.., ranges)| ranges.len());
    match op {
        &HistoryOp::SetRetention { revisions, age } => {
            (held.revisions, held.age) = (revisions, age);
        }
        HistoryOp::RetentionPreview {
            preview,
            revision,
            ranges,
        } => held.preview = Some((*preview, *revision, ranges.clone())),
        HistoryOp::Compacted { preview, ranges } => {
            if held.preview.as_ref().map(|(id, ..)| *id) == *preview {
                held.preview = None;
            }
            held.removed.extend(ranges);
            held.removed.sort_unstable();
        }
        _ => {
            let message = "an operation is not about retention";
            return Err(Error::new(ErrorCode::Corrupt, message));
        }
    }
    // Charged, and never refused by the limit.
    let after = held.preview.as_ref().map_or(0, |(.., ranges)| ranges.len());
    root.bytes = (root.bytes + 64 * after as u64).saturating_sub(64 * before as u64);
    Ok(())
}
