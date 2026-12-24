//! The retained revisions, which `BEGIN AS OF SNAPSHOT` can read.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boundsdb_store::{Committed, Root};
use boundsdb_types::{
    Column, DataType, Error, Revision, TransactionId, Value, limit_exceeded, limits,
};

use crate::Database;

/// What made a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotKind {
    /// A commit of a session.
    Transaction,
    /// A write of the store itself, such as a retention limit or a grant.
    Maintenance,
}

impl SnapshotKind {
    /// The name in output.
    pub fn as_str(self) -> &'static str {
        match self {
            SnapshotKind::Transaction => "transaction",
            SnapshotKind::Maintenance => "maintenance",
        }
    }
}

/// One retained revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snapshot {
    /// The revision that `BEGIN AS OF SNAPSHOT` reads.
    pub revision: Revision,
    /// `None` for a commit that a 1.0 store made.
    pub committed_at: Option<SystemTime>,
    /// The identity that was committed.
    pub transaction: TransactionId,
    /// What made it.
    pub kind: SnapshotKind,
    /// Whether a held pin keeps it.
    pub pinned: bool,
}

fn kind(commit: &Committed) -> SnapshotKind {
    match commit.maintenance {
        true => SnapshotKind::Maintenance,
        false => SnapshotKind::Transaction,
    }
}

fn count(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// The rows of `SHOW SNAPSHOTS`, newest first.
pub(crate) fn show(
    root: &Root,
    limit: u64,
    offset: u64,
) -> Result<(Vec<Column>, Vec<Vec<Value>>), Error> {
    let columns = [
        ("revision", DataType::BigInt),
        ("committed_at", DataType::Timestamp),
        ("transaction", DataType::Text),
        ("kind", DataType::Text),
        ("pinned", DataType::Boolean),
    ];
    let columns = columns.map(|(name, data_type)| Column {
        name: name.into(),
        data_type,
    });
    // Each row holds its values and the texts of its identity and kind.
    let width = columns.len() * size_of::<Value>() + 64;
    let mut rows = Vec::new();
    for commit in root.commits().skip(count(offset)).take(count(limit)) {
        if (rows.len() + 1) * width > limits::MAX_RESULT_BYTES {
            return Err(limit_exceeded("MAX_RESULT_BYTES", limits::MAX_RESULT_BYTES));
        }
        let time = commit.time.and_then(|micros| i64::try_from(micros).ok());
        rows.push(vec![
            Value::BigInt(i64::try_from(commit.revision.0).unwrap_or(i64::MAX)),
            time.map_or(Value::Null, Value::Timestamp),
            Value::Text(commit.transaction.to_string()),
            Value::Text(kind(&commit).as_str().into()),
            Value::Boolean(commit.pinned),
        ]);
    }
    Ok((columns.into(), rows))
}

impl Database {
    /// The retained revisions, newest first, `limit` of them after `offset`.
    pub fn snapshots(&self, limit: u64, offset: u64) -> Result<Vec<Snapshot>, Error> {
        let root = self.store.root();
        let commits = root.commits().skip(count(offset)).take(count(limit));
        let snapshots = commits.map(|commit| Snapshot {
            revision: commit.revision,
            committed_at: commit
                .time
                .and_then(|micros| UNIX_EPOCH.checked_add(Duration::from_micros(micros))),
            transaction: commit.transaction,
            kind: kind(&commit),
            pinned: commit.pinned,
        });
        Ok(snapshots.collect())
    }
}
