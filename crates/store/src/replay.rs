//! Applying stored operations, and replaying the log up to the frontier.

use std::collections::HashMap;

use boundsdb_catalog::Change;
use boundsdb_types::{Digest, Error, ErrorCode, Revision, TransactionId, limits};
use boundsdb_wal::{
    FRAME_HEADER_BYTES, FrameHeader, Frontier, LOG_HEADER_BYTES, MIN_FRAME_BYTES, Op,
};

use crate::root::{Root, Source};

pub(crate) type Identities = HashMap<TransactionId, Revision>;

const LOG: &str = "log-00000001";
const HEADER_END: u64 = LOG_HEADER_BYTES as u64;

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

fn corrupt_at(offset: u64, what: impl std::fmt::Display) -> Error {
    let message = format!("{LOG}: {what} at offset {offset}");
    Error::new(ErrorCode::Corrupt, message)
        .with("file", LOG)
        .with("offset", offset)
}

/// Applies one operation. A refusal leaves the state unfit for use.
pub(crate) fn apply(
    root: &mut Root,
    identities: &mut Identities,
    op: Op,
    source: Source,
) -> Result<(), Error> {
    match op {
        Op::Change(change) => {
            if let (Source::Log, Change::CreateTable { next_row_id, .. }) = (source, &change)
                && *next_row_id != 1
            {
                return Err(damaged("a new table does not start at row 1"));
            }
            root.apply_change(&change)
        }
        Op::InsertRows { table, rows } => root.replay_rows(table, rows, source),
        Op::Identities(pairs) if source == Source::Checkpoint => {
            for (id, revision) in pairs {
                if identities.insert(id, revision).is_some() {
                    return Err(damaged("an identity is stored twice"));
                }
            }
            Ok(())
        }
        Op::Counters {
            next_object_id,
            catalog_version,
        } if source == Source::Checkpoint => {
            root.set_counters(next_object_id, catalog_version);
            Ok(())
        }
        Op::Identities(_) | Op::Counters { .. } => {
            Err(damaged("a checkpoint operation is in the log"))
        }
    }
}

/// The state that the operations of a checkpoint describe. The counters, which
/// come first, are authoritative.
#[allow(dead_code, reason = "no checkpoint is written yet")]
pub(crate) fn from_checkpoint(
    ops: Vec<Op>,
    revision: Revision,
) -> Result<(Root, Identities), Error> {
    let Some(&Op::Counters {
        next_object_id,
        catalog_version,
    }) = ops.first()
    else {
        return Err(damaged("a checkpoint does not start with its counters"));
    };
    let mut root = Root::default();
    let mut identities = Identities::new();
    for op in ops.into_iter().skip(1) {
        if matches!(op, Op::Counters { .. }) {
            return Err(damaged("a checkpoint holds two counters"));
        }
        apply(&mut root, &mut identities, op, Source::Checkpoint)?;
    }
    root.set_counters(next_object_id, catalog_version);
    root.revision = revision;
    Ok((root, identities))
}

/// Verifies and applies the whole frame at `offset`, which follows `previous`
/// as `revision`, and returns its digest.
pub(crate) fn apply_frame(
    root: &mut Root,
    identities: &mut Identities,
    bytes: &[u8],
    offset: u64,
    revision: u64,
    previous: Digest,
) -> Result<Digest, Error> {
    let fail = |what: &str| corrupt_at(offset, what);
    let (frame, header, digest) = boundsdb_wal::decode(bytes).map_err(|e| fail(&e.message))?;
    if frame.revision.0 != revision || header.previous_digest != previous {
        return Err(fail("a frame is out of place"));
    }
    if revision > limits::MAX_COMMITS {
        return Err(fail("more commits than the limit"));
    }
    for op in frame.ops {
        apply(root, identities, op, Source::Log).map_err(|e| fail(&e.message))?;
    }
    if root.catalog().version() != frame.catalog_version {
        return Err(fail("the catalog version does not match"));
    }
    if identities
        .insert(frame.transaction, frame.revision)
        .is_some()
    {
        return Err(fail("an identity is committed twice"));
    }
    root.revision = frame.revision;
    Ok(digest)
}

/// Verifies and applies every frame up to the end that `newest` names, and
/// requires each readable record to match the frame of its revision. `read`
/// returns that many bytes of the log, which the caller knows to be long enough.
/// A row or catalog change that takes the charge above `max_bytes` is refused.
pub(crate) fn replay(
    read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>, Error>,
    header_digest: Digest,
    newest: &Frontier,
    records: &[Option<Frontier>; 2],
    max_bytes: u64,
) -> Result<(Root, Identities), Error> {
    let end = newest.log_end;
    if end.saturating_sub(HEADER_END) > limits::MAX_LOG_SINCE_CHECKPOINT {
        return Err(corrupt_at(HEADER_END, "more log than the limit"));
    }
    let matches = |record: &Frontier, revision: u64, end: u64, digest: Digest| {
        (record.revision.0, record.log_end, record.frame_digest) == (revision, end, digest)
    };
    let mut matched = records.map(|r| r.is_none_or(|r| matches(&r, 0, HEADER_END, header_digest)));
    let mut root = Root::default();
    root.max_bytes = Some(max_bytes);
    let mut identities = Identities::new();
    let mut previous = header_digest;
    let mut offset = HEADER_END;
    let mut revision = 0;
    while offset < end {
        let fail = |what: &str| corrupt_at(offset, what);
        if end - offset < MIN_FRAME_BYTES {
            return Err(fail("a frame is cut short"));
        }
        let head = read(offset, FRAME_HEADER_BYTES)?;
        let header = FrameHeader::decode(&head).ok_or_else(|| fail("a damaged frame header"))?;
        let length = header.frame_length();
        if length > end - offset {
            return Err(fail("a frame passes the frontier"));
        }
        let bytes = read(offset, length as usize)?;
        revision += 1;
        let digest = apply_frame(
            &mut root,
            &mut identities,
            &bytes,
            offset,
            revision,
            previous,
        )?;
        offset += length;
        previous = digest;
        for (found, record) in matched.iter_mut().zip(records) {
            *found |= record.is_some_and(|r| matches(&r, revision, offset, digest));
        }
    }
    if !matched.iter().all(|&found| found) || !matches(newest, revision, offset, previous) {
        return Err(corrupt_at(HEADER_END, "no frame matches the frontier"));
    }
    Ok((root, identities))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boundsdb_catalog::{ColumnDef, Key, Table};
    use boundsdb_types::{ConstraintId, DataType, FieldId, TableId, Value};
    use boundsdb_wal::RowBlock;

    use super::*;

    fn create(next_row_id: u64) -> Op {
        let column = |id, name: &str| ColumnDef {
            id: FieldId(id),
            name: name.into(),
            data_type: DataType::BigInt,
            nullable: false,
        };
        Op::Change(Change::CreateTable {
            table: Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: 3,
                columns: vec![column(1, "a"), column(2, "b")],
                keys: vec![Key {
                    id: ConstraintId(2),
                    primary: true,
                    fields: vec![FieldId(1)],
                }],
                checks: Vec::new(),
            },
            next_row_id,
        })
    }

    fn rows(first_row_id: u64, keys: &[i64]) -> Op {
        Op::InsertRows {
            table: TableId(1),
            rows: Arc::new(RowBlock {
                first_row_id,
                fields: vec![FieldId(1), FieldId(2)],
                types: vec![DataType::BigInt; 2],
                values: keys
                    .iter()
                    .flat_map(|&k| [Value::BigInt(k), Value::BigInt(0)])
                    .collect(),
            }),
        }
    }

    #[test]
    fn every_operation_applies_and_wrong_ones_are_refused() {
        let id = TransactionId([1; 16]);
        let counters = Op::Counters {
            next_object_id: 9,
            catalog_version: 7,
        };
        let stored = vec![
            counters.clone(),
            create(10),
            rows(2, &[1, 2]),
            rows(5, &[3]),
            Op::Identities(vec![(id, Revision(1))]),
        ];
        let (mut root, identities) = from_checkpoint(stored, Revision(4)).unwrap();
        assert_eq!(identities[&id], Revision(1));
        let catalog = root.catalog();
        assert_eq!((catalog.next_object_id(), catalog.version()), (9, 7));
        // Table `t`, columns `a` and `b` and a key on `a`; two blocks of two
        // columns; per row two values of 32 bytes and a key entry of 64 with one.
        let held = (257 + 2 * 257 + 2 * 256) + 2 * (320 + 2 * 16) + 3 * 160;
        assert_eq!((root.row_count(TableId(1)), root.bytes()), (3, held));

        let mut identities = Identities::new();
        for (wrong, why) in [
            (rows(10, &[3]), "a stored key"),
            (rows(10, &[4, 4]), "a repeated key"),
            (rows(11, &[4]), "a gap in row IDs"),
            (counters.clone(), "counters in the log"),
            (Op::Identities(Vec::new()), "identities in the log"),
            (create(1), "a used ID"),
        ] {
            let refused = apply(&mut root.clone(), &mut identities, wrong, Source::Log);
            assert!(refused.is_err(), "{why}");
        }

        let before = root.clone();
        let changes = [
            Change::RenameTable(TableId(1), "u".into()),
            Change::RenameColumn(TableId(1), FieldId(2), "c".into()),
            Change::DropColumn(TableId(1), FieldId(2)),
        ];
        for change in changes {
            apply(&mut root, &mut identities, Op::Change(change), Source::Log).unwrap();
        }
        // Only the entry of the dropped column is freed.
        assert_eq!(root.bytes(), held - 257);
        assert_eq!(root.rows(TableId(1)).count(), 3);
        let drop = Op::Change(Change::DropTable(TableId(1)));
        apply(&mut root, &mut identities, drop, Source::Log).unwrap();
        assert_eq!((root.bytes(), root.row_count(TableId(1))), (0, 0));
        // The older root is untouched.
        assert_eq!((before.bytes(), before.row_count(TableId(1))), (held, 3));
    }
}
