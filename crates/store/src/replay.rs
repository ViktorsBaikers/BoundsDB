//! Applying stored operations, and replaying the log after a checkpoint.

use std::collections::HashMap;

use boundsdb_catalog::Change;
use boundsdb_types::{Digest, Error, ErrorCode, Revision, TransactionId, limits};
use boundsdb_wal::frame::open_frame;
use boundsdb_wal::{Op, ops};

use crate::open::{HEADER_END, LOG, corrupt_at};
use crate::root::{Root, Source};

pub(crate) type Identities = HashMap<TransactionId, Revision>;

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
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
            if let Change::CreateTable { next_row_id, .. } = &change {
                match source {
                    Source::Log if *next_row_id != 1 => {
                        return Err(damaged("a new table does not start at row 1"));
                    }
                    // Far past any store lifetime; the next row IDs must not overflow.
                    Source::Checkpoint if !(1..=u64::MAX / 2).contains(next_row_id) => {
                        return Err(damaged("the next row ID of a table is out of range"));
                    }
                    _ => {}
                }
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
        // `from_checkpoint` takes the one `Counters` of a checkpoint.
        Op::Counters { .. } if source == Source::Checkpoint => {
            Err(damaged("a checkpoint holds two counters"))
        }
        Op::Identities(_) | Op::Counters { .. } => {
            Err(damaged("a checkpoint operation is in the log"))
        }
    }
}

/// The state that the operations of a checkpoint describe. The counters, which
/// come first, are authoritative.
pub(crate) fn from_checkpoint(
    ops: impl IntoIterator<Item = Result<Op, Error>>,
    revision: Revision,
    max_bytes: u64,
) -> Result<(Root, Identities), Error> {
    let mut ops = ops.into_iter();
    let Some(Op::Counters {
        next_object_id,
        catalog_version,
    }) = ops.next().transpose()?
    else {
        return Err(damaged("a checkpoint does not start with its counters"));
    };
    // Far past any store lifetime; the next DDL must not overflow.
    if catalog_version > u64::MAX / 2 {
        return Err(damaged("the catalog version is out of range"));
    }
    let mut root = Root::default();
    root.max_bytes = Some(max_bytes);
    let mut identities = Identities::new();
    for op in ops {
        apply(&mut root, &mut identities, op?, Source::Checkpoint)?;
        // One for each commit: a bound for a hostile file.
        if identities.len() as u64 > revision.0 {
            return Err(damaged("more identities than commits"));
        }
    }
    // A later table must not take an ID that is in use.
    if next_object_id < root.catalog().next_object_id() {
        return Err(damaged("the object counter is behind the tables"));
    }
    root.set_counters(next_object_id, catalog_version);
    root.revision = revision;
    Ok((root, identities))
}

/// Verifies and applies the whole frame at `offset`, which follows `previous`
/// as `revision`, and returns its digest. Each operation is applied and charged
/// before the next is decoded. A refusal leaves the state unfit for use.
pub(crate) fn apply_frame(
    root: &mut Root,
    identities: &mut Identities,
    bytes: &[u8],
    offset: u64,
    revision: u64,
    previous: Digest,
) -> Result<Digest, Error> {
    let fail = |what: &str| corrupt_at(LOG, offset, what);
    let (header, body, digest) =
        open_frame(bytes).ok_or_else(|| fail("a frame does not verify"))?;
    if header.revision.0 != revision || header.previous_digest != previous {
        return Err(fail("a frame is out of place"));
    }
    if revision > limits::MAX_COMMITS {
        return Err(fail("more commits than the limit"));
    }
    for op in ops::read_ops(body, header.op_count as usize) {
        op.and_then(|op| apply(root, identities, op, Source::Log))
            .map_err(|e| fail(&e.message))?;
    }
    if root.catalog().version() != header.catalog_version {
        return Err(fail("the catalog version does not match"));
    }
    if identities
        .insert(header.transaction, header.revision)
        .is_some()
    {
        return Err(fail("an identity is committed twice"));
    }
    root.revision = header.revision;
    Ok(digest)
}

/// A revision that the log holds, where its frame ends and its digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark {
    pub revision: Revision,
    pub log_end: u64,
    pub digest: Digest,
}

/// The committed state while the log is read from its start. Frames up to the
/// loaded checkpoint are verified, and later ones are applied to its state.
pub(crate) struct Replay {
    pub root: Root,
    pub identities: Identities,
    /// The loaded checkpoint, or the log header.
    pub base: Mark,
    /// The last frame read.
    pub at: Mark,
    /// The frontier records and the other checkpoint, until a frame matches.
    wanted: Vec<Mark>,
}

impl Replay {
    /// `loaded` is the newest checkpoint and its state, and each mark of
    /// `wanted` has to be in the log.
    pub fn new(
        header_digest: Digest,
        loaded: Option<(Mark, Root, Identities)>,
        mut wanted: Vec<Mark>,
        max_bytes: u64,
    ) -> Replay {
        let start = Mark {
            revision: Revision(0),
            log_end: HEADER_END,
            digest: header_digest,
        };
        let (base, root, identities) = loaded.unwrap_or_else(|| {
            let mut root = Root::default();
            root.max_bytes = Some(max_bytes);
            (start, root, Identities::new())
        });
        wanted.retain(|mark| *mark != start);
        Replay {
            root,
            identities,
            base,
            at: start,
            wanted,
        }
    }

    /// Takes the whole frame that follows the last one. The log that follows
    /// the checkpoint is bounded.
    pub fn frame(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let offset = self.at.log_end;
        let log_end = offset + bytes.len() as u64;
        if log_end.saturating_sub(self.base.log_end) > limits::MAX_LOG_SINCE_CHECKPOINT {
            return Err(corrupt_at(LOG, offset, "more log than the limit"));
        }
        let revision = self.at.revision.0 + 1;
        let digest = if revision > self.base.revision.0 {
            apply_frame(
                &mut self.root,
                &mut self.identities,
                bytes,
                offset,
                revision,
                self.at.digest,
            )?
        } else {
            // Its operations are in the checkpoint: decoding them into values
            // again would only cost memory.
            let (header, _, digest) = open_frame(bytes)
                .ok_or_else(|| corrupt_at(LOG, offset, "a frame does not verify"))?;
            if header.revision.0 != revision || header.previous_digest != self.at.digest {
                return Err(corrupt_at(LOG, offset, "a frame is out of place"));
            }
            if self.identities.get(&header.transaction) != Some(&header.revision) {
                return Err(corrupt_at(LOG, offset, "the checkpoint lacks an identity"));
            }
            if revision == self.base.revision.0
                && header.catalog_version != self.root.catalog().version()
            {
                return Err(corrupt_at(
                    LOG,
                    offset,
                    "the catalog version does not match",
                ));
            }
            digest
        };
        self.at = Mark {
            revision: Revision(revision),
            log_end,
            digest,
        };
        if revision == self.base.revision.0
            && (self.at != self.base || self.identities.len() as u64 != revision)
        {
            return Err(corrupt_at(
                LOG,
                offset,
                "the checkpoint does not match its frame",
            ));
        }
        self.wanted.retain(|mark| *mark != self.at);
        Ok(())
    }

    /// The log holds the checkpoint and every mark.
    pub fn finish(self) -> Result<(Root, Identities), Error> {
        if self.at.revision < self.base.revision {
            return Err(corrupt_at(
                LOG,
                self.at.log_end,
                "ends before the checkpoint",
            ));
        }
        if !self.wanted.is_empty() {
            return Err(corrupt_at(
                LOG,
                HEADER_END,
                "no frame matches a frontier record or checkpoint",
            ));
        }
        Ok((self.root, self.identities))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boundsdb_catalog::{ColumnDef, Key, Table};
    use boundsdb_types::{ConstraintId, DataType, FieldId, TableId, Value};
    use boundsdb_wal::{Frame, RowBlock};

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
        let stored = stored.into_iter().map(Ok);
        let max = limits::MAX_STORE_BYTES;
        let (mut root, identities) = from_checkpoint(stored, Revision(4), max).unwrap();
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

        let max_bytes = limits::MAX_STORE_BYTES;
        for next_row_id in [0, u64::MAX / 2 + 1, u64::MAX] {
            let stored = [counters.clone(), create(next_row_id)].map(Ok);
            let refused = from_checkpoint(stored, Revision(1), max_bytes).err();
            assert_eq!(refused.map(|e| e.code), Some(ErrorCode::Corrupt));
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

    #[test]
    fn a_frame_is_charged_before_its_next_operation_is_decoded() {
        let table = Table {
            id: TableId(1),
            name: "t".into(),
            next_field_id: 2,
            columns: vec![ColumnDef {
                id: FieldId(1),
                name: "a".into(),
                data_type: DataType::BigInt,
                nullable: true,
            }],
            keys: Vec::new(),
            checks: Vec::new(),
        };
        let nulls = |first_row_id| Op::InsertRows {
            table: TableId(1),
            rows: Arc::new(RowBlock {
                first_row_id,
                fields: vec![FieldId(1)],
                types: vec![DataType::BigInt],
                values: vec![Value::Null; 100],
            }),
        };
        let create = Op::Change(Change::CreateTable {
            table,
            next_row_id: 1,
        });
        let frame = Frame {
            transaction: TransactionId([1; 16]),
            revision: Revision(1),
            catalog_version: 1,
            ops: vec![create, nulls(1), nulls(101)],
        };
        let (bytes, _) = boundsdb_wal::encode(&frame, [5; 32]).unwrap();
        let (header, body, _) = open_frame(&bytes).unwrap();
        // The codec byte of the last operation, which stands after its tag,
        // length and table.
        let mut last = Vec::new();
        ops::encode_op(&frame.ops[2], &mut last);
        let mut body = body.to_vec();
        let at = body.len() - last.len() + 9;
        body[at] = 1;
        let (bytes, _) = boundsdb_wal::frame::seal_frame(&header, &body);
        let refusal = |max_bytes| {
            let mut root = Root::default();
            root.max_bytes = Some(max_bytes);
            let mut identities = Identities::new();
            let applied = apply_frame(&mut root, &mut identities, &bytes, 96, 1, [5; 32]);
            applied.unwrap_err().message
        };
        let whole = refusal(limits::MAX_STORE_BYTES);
        assert!(whole.contains("an unknown row codec"), "{whole}");
        // The first rows fit no more, so the damaged ones are never reached.
        let charged = refusal(2000);
        assert!(charged.contains("MAX_STORE_BYTES"), "{charged}");
    }

    #[test]
    fn a_covered_frame_with_one_wrong_field_is_refused() {
        let (id, header_digest) = (TransactionId([1; 16]), [5; 32]);
        // The checkpoint agrees with everything about the frame but the field.
        let feed = |revision, previous, transaction, catalog_version, held| {
            let frame = Frame {
                transaction,
                revision: Revision(revision),
                catalog_version,
                ops: Vec::new(),
            };
            let (bytes, digest) = boundsdb_wal::encode(&frame, previous).unwrap();
            let base = Mark {
                revision: Revision(1),
                log_end: HEADER_END + bytes.len() as u64,
                digest,
            };
            let identities = Identities::from([(id, Revision(held))]);
            let loaded = Some((base, Root::default(), identities));
            let max = limits::MAX_STORE_BYTES;
            let mut replay = Replay::new(header_digest, loaded, Vec::new(), max);
            replay.frame(&bytes).map_err(|error| error.message)
        };
        assert_eq!(feed(1, header_digest, id, 0, 1), Ok(()));
        let other = TransactionId([2; 16]);
        for (found, why) in [
            (feed(2, header_digest, id, 0, 2), "out of place"),
            (feed(1, [6; 32], id, 0, 1), "out of place"),
            (feed(1, header_digest, other, 0, 1), "lacks an identity"),
            (feed(1, header_digest, id, 0, 2), "lacks an identity"),
            (feed(1, header_digest, id, 1, 1), "catalog version"),
        ] {
            let message = found.expect_err(why);
            assert!(message.contains(why), "{message}");
        }
    }
}
