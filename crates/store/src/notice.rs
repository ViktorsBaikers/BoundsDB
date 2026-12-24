use boundsdb_types::{DatabaseId, Revision};
use boundsdb_wal::{field, seal};

pub const MAX_NOTICES: usize = 16;
pub const MAX_NOTICES_BYTES: usize = 32 + MAX_NOTICES * 32 + 32;

/// What an open found that the host should know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NoticeKind {
    /// One of the two records of the newest commit was damaged; keep a copy of the database.
    FrontierRecordDamaged = 1,
    /// An unacknowledged end of the log was discarded; look the last transaction up before a retry.
    TailDiscarded = 2,
    /// The record of earlier notices was damaged; the data needs no action.
    NoticesDamaged = 3,
    /// A write turned the store into format 1.1, which position 1 builds refuse.
    FormatUpgraded = 4,
    /// No backup makes a repair possible.
    NoBackup = 5,
    /// Many data files; a compaction merges them.
    ManyFiles = 6,
    /// Older backups may no longer roll forward.
    KeepBackup = 7,
    /// The listed revisions are removed for good.
    RemovalIsPermanent = 8,
    /// The new store replaces the damaged one.
    StoreReplaced = 9,
}

impl NoticeKind {
    /// The name in output, such as `TAIL_DISCARDED`.
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeKind::FrontierRecordDamaged => "FRONTIER_RECORD_DAMAGED",
            NoticeKind::TailDiscarded => "TAIL_DISCARDED",
            NoticeKind::NoticesDamaged => "NOTICES_DAMAGED",
            NoticeKind::FormatUpgraded => "FORMAT_UPGRADED",
            NoticeKind::NoBackup => "NO_BACKUP",
            NoticeKind::ManyFiles => "MANY_FILES",
            NoticeKind::KeepBackup => "KEEP_BACKUP",
            NoticeKind::RemovalIsPermanent => "REMOVAL_IS_PERMANENT",
            NoticeKind::StoreReplaced => "STORE_REPLACED",
        }
    }
}

/// One finding of an open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Notice {
    /// What was found.
    pub kind: NoticeKind,
    /// Which frontier record, 0 or 1; zero for the other kinds.
    pub slot: u32,
    /// The newest revision at that open.
    pub revision: Revision,
    /// Where the discarded end of the log began, in bytes; zero for the other kinds.
    pub offset: u64,
    /// How many bytes were discarded; zero for the other kinds.
    pub length: u64,
}

impl Notice {
    /// A field that the kind does not set must be zero.
    fn is_valid(&self) -> bool {
        let tail = self.kind == NoticeKind::TailDiscarded;
        let slots = if self.kind == NoticeKind::FrontierRecordDamaged {
            2
        } else {
            1
        };
        self.slot < slots && (tail || (self.offset == 0 && self.length == 0))
    }
}

/// Encodes the newest `MAX_NOTICES` of `notices`, which are oldest first.
pub fn encode(database_id: DatabaseId, notices: &[Notice]) -> Vec<u8> {
    let notices = &notices[notices.len().saturating_sub(MAX_NOTICES)..];
    let mut out = Vec::with_capacity(MAX_NOTICES_BYTES);
    out.extend_from_slice(b"BNDSNOTE");
    out.extend_from_slice(&(notices.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&database_id.0);
    for notice in notices {
        out.extend_from_slice(&(notice.kind as u32).to_le_bytes());
        out.extend_from_slice(&notice.slot.to_le_bytes());
        out.extend_from_slice(&notice.revision.0.to_le_bytes());
        out.extend_from_slice(&notice.offset.to_le_bytes());
        out.extend_from_slice(&notice.length.to_le_bytes());
    }
    out.extend_from_slice(&[0; 32]);
    seal(&mut out);
    out
}

/// Returns the records only for the exact canonical bytes of this database.
pub fn decode(bytes: &[u8], database_id: DatabaseId) -> Option<Vec<Notice>> {
    if bytes.len() < 64 || bytes.len() > MAX_NOTICES_BYTES || !(bytes.len() - 64).is_multiple_of(32)
    {
        return None;
    }
    let notices = bytes[32..bytes.len() - 32]
        .as_chunks::<32>()
        .0
        .iter()
        .map(|record| {
            let kind = match u32::from_le_bytes(field(record, 0)) {
                1 => NoticeKind::FrontierRecordDamaged,
                2 => NoticeKind::TailDiscarded,
                3 => NoticeKind::NoticesDamaged,
                _ => return None,
            };
            let notice = Notice {
                kind,
                slot: u32::from_le_bytes(field(record, 4)),
                revision: Revision(u64::from_le_bytes(field(record, 8))),
                offset: u64::from_le_bytes(field(record, 16)),
                length: u64::from_le_bytes(field(record, 24)),
            };
            notice.is_valid().then_some(notice)
        })
        .collect::<Option<Vec<_>>>()?;
    (encode(database_id, &notices) == bytes).then_some(notices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_records_and_refuses_other_bytes() {
        let id = DatabaseId([7; 16]);
        let records: Vec<Notice> = (0..17)
            .map(|n| Notice {
                kind: NoticeKind::TailDiscarded,
                slot: 0,
                revision: Revision(n),
                offset: 96,
                length: n,
            })
            .collect();
        let bytes = encode(id, &records);
        assert_eq!(bytes.len(), MAX_NOTICES_BYTES);
        assert_eq!(decode(&bytes, id).unwrap(), records[1..]);
        assert_eq!(decode(&bytes, DatabaseId([8; 16])), None);
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 1;
            assert_eq!(decode(&damaged, id), None, "byte {at}");
        }
        let stray = Notice {
            kind: NoticeKind::NoticesDamaged,
            ..records[1]
        };
        assert_eq!(decode(&encode(id, &[stray]), id), None);
    }
}
