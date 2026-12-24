//! Applying stored operations, replaying the log, and reading a table from it again.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use boundsdb_catalog::Change;
use boundsdb_types::{
    DatabaseId, Digest, Error, ErrorCode, Revision, TableId, TransactionId, limits,
};
use boundsdb_wal::frame::open_frame;
use boundsdb_wal::{FRAME_HEADER_BYTES, FrameHeader, Op, ops};

use crate::Vfs;
use crate::open::{HEADER_END, LOG, corrupt_at, header_digest, unreadable};
use crate::root::{Root, Source};
use crate::version::TableData;

pub(crate) type Identities = HashMap<TransactionId, Revision>;

fn damaged(why: &str) -> Error {
    Error::new(ErrorCode::Corrupt, why)
}

/// Applies one operation of a frame. A refusal leaves the state unfit for use.
pub(crate) fn apply(root: &mut Root, op: Op, source: Source) -> Result<(), Error> {
    match op {
        Op::Change(change) => {
            if let Change::CreateTable { next_row_id, .. } = &change
                && *next_row_id != 1
            {
                return Err(damaged("a new table does not start at row 1"));
            }
            root.apply_change(&change)
        }
        Op::InsertRows { table, rows } => root.apply_insert(table, rows, source),
        Op::UpdateRows { table, rows } => root.apply_update(table, rows, &mut |_| Ok(())),
        Op::DeleteRows { table, ids } => root.apply_delete(table, &ids),
        Op::History(history) => root.apply_history(&history),
        Op::Identities(_) | Op::Counters { .. } => {
            Err(damaged("a checkpoint operation is in the log"))
        }
    }
}

/// Applies every operation of one frame that verifies, each before the next is decoded,
/// and records the revision.
fn apply_body(
    root: &mut Root,
    identities: &mut Identities,
    (header, body): (&FrameHeader, &[u8]),
    offset: u64,
) -> Result<(), Error> {
    let fail = |what: &str| corrupt_at(LOG, offset, what);
    if header.revision.0 > limits::MAX_COMMITS {
        return Err(fail("more commits than the limit"));
    }
    // No frame of format 1.0 follows one of 1.1.
    let later = root.commits.as_ref().is_some_and(|c| c.time.is_some());
    if header.stamp.is_none() && later {
        return Err(fail("a frame of format 1.0 follows one of 1.1"));
    }
    let source = match header.stamp {
        None => Source::Log,
        Some(_) => Source::Net,
    };
    root.revision = Revision(header.revision.0 - 1);
    root.draft = true;
    for op in ops::read_ops(body, header.op_count as usize) {
        op.and_then(|op| {
            if header.stamp.is_none() && !op.fits_format_1_0() {
                return Err(damaged("a frame of format 1.0 holds a later operation"));
            }
            apply(root, op, source)
        })
        .map_err(|e| fail(&e.message))?;
        #[cfg(feature = "fault-injection")]
        {
            root.peak = root.peak.max(root.bytes);
        }
    }
    root.finish().map_err(|e| fail(&e.message))?;
    if identities
        .insert(header.transaction, header.revision)
        .is_some()
    {
        return Err(fail("an identity is committed twice"));
    }
    let time = header.stamp.map(|stamp| stamp.commit_time);
    let maintenance = header.stamp.is_some_and(|stamp| stamp.maintenance);
    root.seal(header.revision, header.transaction, time, maintenance);
    Ok(())
}

/// A revision that the log holds, where its frame ends and its digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark {
    pub revision: Revision,
    pub log_end: u64,
    pub digest: Digest,
}

/// The committed state while the log is read from its start.
pub(crate) struct Replay {
    pub root: Root,
    pub identities: Identities,
    /// The newest checkpoint, or the log header.
    pub base: Mark,
    /// The counters and identities of that checkpoint, which its frames must agree with.
    covered: Option<(Root, Identities)>,
    /// The last frame read.
    pub at: Mark,
    /// The frontier records and the other checkpoint, until a frame matches.
    wanted: Vec<Mark>,
    /// Whether a boot slot is of format 1.1, so that the log can hold its frames.
    pub history: bool,
}

impl Replay {
    /// `loaded` is the newest checkpoint with its counters and identities, and each mark
    /// of `wanted` has to be in the log. A state that would pass `max_bytes` is refused.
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
        let (base, covered) = match loaded {
            Some((base, root, identities)) => (base, Some((root, identities))),
            None => (start, None),
        };
        let root = Root::loader(max_bytes);
        wanted.retain(|mark| *mark != start);
        Replay {
            root,
            identities: Identities::new(),
            base,
            covered,
            at: start,
            wanted,
            history: true,
        }
    }

    /// Takes the whole frame that follows the last one.
    pub fn frame(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let offset = self.at.log_end;
        let log_end = offset + bytes.len() as u64;
        let fail = |what: &str| corrupt_at(LOG, offset, what);
        let revision = self.at.revision.0 + 1;
        let (header, body, digest) =
            open_frame(bytes).ok_or_else(|| fail("a frame does not verify"))?;
        if header.revision.0 != revision || header.previous_digest != self.at.digest {
            return Err(fail("a frame is out of place"));
        }
        if header.stamp.is_some() && !self.history {
            return Err(fail("a frame of format 1.1 is in a 1.0 store"));
        }
        match &self.covered {
            Some((loaded, identities)) if revision <= self.base.revision.0 => {
                if identities.get(&header.transaction) != Some(&header.revision) {
                    return Err(fail("the checkpoint lacks an identity"));
                }
                let catalog = loaded.catalog();
                if revision == self.base.revision.0 && header.catalog_version != catalog.version() {
                    return Err(fail("the catalog version does not match"));
                }
                apply_body(
                    &mut self.root,
                    &mut self.identities,
                    (&header, body),
                    offset,
                )?;
                // The counters of a checkpoint are authoritative.
                if revision == self.base.revision.0 {
                    let next = catalog.next_object_id();
                    if next < self.root.catalog().next_object_id() {
                        return Err(fail("the object counter is behind the tables"));
                    }
                    self.root.set_counters(next, catalog.version());
                }
            }
            _ => {
                apply_body(
                    &mut self.root,
                    &mut self.identities,
                    (&header, body),
                    offset,
                )?;
                if self.root.catalog().version() != header.catalog_version {
                    return Err(fail("the catalog version does not match"));
                }
            }
        }
        self.at = Mark {
            revision: Revision(revision),
            log_end,
            digest,
        };
        if revision == self.base.revision.0
            && (self.at != self.base || self.identities.len() as u64 != revision)
        {
            return Err(fail("the checkpoint does not match its frame"));
        }
        self.wanted.retain(|mark| *mark != self.at);
        Ok(())
    }

    /// The log holds the checkpoint and every mark.
    pub fn finish(mut self) -> Result<(Root, Identities), Error> {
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
        self.root.loaded();
        Ok((self.root, self.identities))
    }
}

/// What an open may hold, whatever the lowered limits say.
pub(crate) fn loaded_bound() -> u64 {
    // A test cannot write a log that passes the bound, so it lowers it.
    #[cfg(test)]
    if let Some(bound) = BOUND.get() {
        return bound;
    }
    2 * limits::MAX_HELD_BYTES
}

#[cfg(test)]
thread_local!(static BOUND: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) });

/// The log of an open store, which still holds the rows that were dropped from memory.
pub(crate) struct LogSource {
    pub vfs: Arc<dyn Vfs>,
    pub dir: PathBuf,
    pub database_id: DatabaseId,
}

impl LogSource {
    /// The rows of one table up to `revision`, read frame by frame.
    pub fn table_at(&self, table: TableId, revision: Revision) -> Result<Arc<TableData>, Error> {
        let failed = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                corrupt_at(LOG, 0, error)
            }
            _ => unreadable(&self.dir, LOG, error),
        };
        let file = self.vfs.open(&self.dir.join(LOG)).map_err(failed)?;
        let read = |offset: u64, length: usize| {
            let mut bytes = vec![0; length];
            file.read_at(&mut bytes, offset).map_err(failed)?;
            Ok::<_, Error>(bytes)
        };
        let header = read(0, HEADER_END as usize)?;
        let mut previous = header_digest(&header, self.database_id)
            .ok_or_else(|| corrupt_at(LOG, 0, "damaged header"))?;
        let mut root = Root::reader(table);
        let mut identities = Identities::new();
        let mut offset = HEADER_END;
        while root.revision() < revision {
            let fail = |what: &str| corrupt_at(LOG, offset, what);
            let head = read(offset, FRAME_HEADER_BYTES)?;
            let length = FrameHeader::decode(&head)
                .ok_or_else(|| fail("a damaged frame header"))?
                .frame_length();
            let bytes = read(offset, length as usize)?;
            let (header, body, digest) =
                open_frame(&bytes).ok_or_else(|| fail("a frame does not verify"))?;
            if header.revision.0 != root.revision().0 + 1 || header.previous_digest != previous {
                return Err(fail("a frame is out of place"));
            }
            apply_body(&mut root, &mut identities, (&header, body), offset)?;
            previous = digest;
            offset += length;
        }
        let data = root.data(table).cloned();
        data.ok_or_else(|| corrupt_at(LOG, offset, "a read table is not in the log"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use boundsdb_catalog::{ColumnDef, Key, Table};
    use boundsdb_types::{ConstraintId, DataType, FieldId, RowId, TableId, Value};
    use boundsdb_wal::{Frame, Frontier, LogHeader, RowBlock, Stamp, Updates};

    use super::*;
    use crate::open::FRONTIER;
    use crate::sim::Sim;
    use crate::{Staged, Store};

    fn create(next_row_id: u64) -> Op {
        let column = |id, name: &str| ColumnDef {
            id: FieldId(id),
            name: name.into(),
            data_type: DataType::BigInt,
            nullable: false,
            default: None,
            missing: None,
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
        let mut root = Root::default();
        for op in [create(1), rows(2, &[1, 2]), rows(5, &[3])] {
            apply(&mut root, op, Source::Net).unwrap();
        }
        // Table `t`, columns `a` and `b` and a key on `a`; two blocks of two
        // columns; per row two values of 32 bytes and a key entry of 64 with one.
        let held = (257 + 2 * 257 + 2 * 256) + 2 * (320 + 2 * 16) + 3 * 160;
        assert_eq!((root.row_count(TableId(1)), root.bytes()), (3, held));

        let text = |default, missing| {
            Op::Change(Change::ColumnState {
                table: TableId(1),
                field: FieldId(2),
                data_type: DataType::BigInt,
                nullable: false,
                default,
                missing,
            })
        };
        let x = || Some(Value::Text("x".into()));
        let counters = Op::Counters {
            next_object_id: 9,
            catalog_version: 7,
        };
        for (wrong, why) in [
            (rows(6, &[3]), "a stored key"),
            (rows(6, &[4, 4]), "a repeated key"),
            (rows(7, &[4]), "a gap in row IDs"),
            (counters, "counters in the log"),
            (Op::Identities(Vec::new()), "identities in the log"),
            (create(1), "a used ID"),
            (create(10), "a new table past row 1"),
            (text(x(), None), "a TEXT default on a BIGINT column"),
            (text(None, x()), "a TEXT missing value on a BIGINT column"),
        ] {
            let refused = apply(&mut root.clone(), wrong, Source::Log);
            assert!(refused.is_err(), "{why}");
        }

        let before = root.clone();
        let changes = [
            Change::RenameTable(TableId(1), "u".into()),
            Change::RenameColumn(TableId(1), FieldId(2), "c".into()),
            Change::DropColumn(TableId(1), FieldId(2)),
        ];
        for change in changes {
            apply(&mut root, Op::Change(change), Source::Log).unwrap();
        }
        // Only the entry of the dropped column is freed.
        assert_eq!(root.bytes(), held - 257);
        assert_eq!(root.live(TableId(1)).count(), 3);
        let drop = Op::Change(Change::DropTable(TableId(1)));
        apply(&mut root, drop, Source::Log).unwrap();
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
                default: None,
                missing: None,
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
            stamp: None,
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
            let mut replay = Replay::new([5; 32], None, Vec::new(), max_bytes);
            replay.frame(&bytes).unwrap_err().message
        };
        let whole = refusal(limits::MAX_HELD_BYTES);
        assert!(whole.contains("an unknown row codec"), "{whole}");
        // The first rows fit no more, so the damaged ones are never reached.
        let charged = refusal(2000);
        assert!(charged.contains("MAX_HELD_BYTES"), "{charged}");
    }

    /// No build writes a state above twice the limit, so a log that would give one is
    /// refused at the first row above it, before anything more of it is read.
    #[test]
    fn an_open_stops_at_twice_the_held_limit() {
        assert_eq!(loaded_bound(), 2 * limits::MAX_HELD_BYTES);
        let table = Table {
            id: TableId(1),
            name: "t".into(),
            next_field_id: 2,
            columns: vec![ColumnDef {
                id: FieldId(1),
                name: "a".into(),
                data_type: DataType::BigInt,
                nullable: true,
                default: None,
                missing: None,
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
            stamp: None,
            ops: vec![create, nulls(1), nulls(101), nulls(201)],
        };
        let (bytes, _) = boundsdb_wal::encode(&frame, [5; 32]).unwrap();
        let (header, body, _) = open_frame(&bytes).unwrap();
        let mut last = Vec::new();
        ops::encode_op(&frame.ops[3], &mut last);
        let mut body = body.to_vec();
        let at = body.len() - last.len() + 9;
        body[at] = 1;
        let (bytes, _) = boundsdb_wal::frame::seal_frame(&header, &body);
        let refusal = |max_bytes| {
            let mut replay = Replay::new([5; 32], None, Vec::new(), max_bytes);
            let error = replay.frame(&bytes).unwrap_err();
            assert_eq!(error.code, ErrorCode::Corrupt, "{error}");
            error.message
        };
        let whole = refusal(loaded_bound());
        assert!(whole.contains("an unknown row codec"), "{whole}");
        // The table, the first block and ten rows of the second one fit.
        let charged = refusal((2 * 257) + (336 + 100 * 32) + (336 + 10 * 32));
        assert!(charged.contains("MAX_HELD_BYTES"), "{charged}");

        // The shipped open passes that bound, whatever limits the store is given.
        let sim = Sim::new();
        let path = Path::new("/db");
        let store = created(&sim);
        let mut staged = Staged::new(&store.root());
        staged.change(table_of_one()).unwrap();
        let mut rows = (0..100).map(|_| Ok(vec![Value::Null]));
        staged
            .insert(TableId(1), &mut rows, &mut |_| Ok(()))
            .unwrap();
        store.commit(TransactionId([1; 16]), staged).unwrap();
        drop(store);
        let open = || Store::open(Arc::new(sim.clone()), path, Default::default());
        BOUND.set(Some(1000));
        let error = open().err().expect("a refusal");
        BOUND.set(None);
        assert_eq!(error.code, ErrorCode::Corrupt, "{error}");
        assert!(error.message.contains("MAX_HELD_BYTES"), "{error}");
        open().unwrap();
    }

    /// Row operations before and after dropped columns, which no build writes in one
    /// frame: the open charges every block once, whatever it gave up with its columns.
    #[test]
    fn a_frame_that_drops_a_column_between_updates_opens_or_is_corrupt() {
        const T: TableId = TableId(1);
        for drops in 0..6 {
            let sim = Sim::new();
            let store = created(&sim);
            let columns = (1..7).map(|id| ColumnDef {
                id: FieldId(id),
                name: format!("c{id}"),
                data_type: DataType::Text,
                nullable: true,
                default: None,
                missing: None,
            });
            let table = Table {
                id: T,
                name: "t".into(),
                next_field_id: 7,
                columns: columns.collect(),
                keys: Vec::new(),
                checks: Vec::new(),
            };
            let mut staged = Staged::new(&store.root());
            let next_row_id = 1;
            staged
                .change(Change::CreateTable { table, next_row_id })
                .unwrap();
            store.commit(TransactionId([1; 16]), staged).unwrap();
            let version = store.root().catalog().version();
            drop(store);

            let fields = |dropped: u32| (dropped + 1..7).map(FieldId).collect::<Vec<_>>();
            let types = |dropped: u32| vec![DataType::Text; 6 - dropped as usize];
            let insert = |first_row_id| Op::InsertRows {
                table: T,
                rows: Arc::new(RowBlock {
                    first_row_id,
                    fields: fields(0),
                    types: types(0),
                    values: vec![Value::Null; 6],
                }),
            };
            let update = |dropped: u32, value: Value| Op::UpdateRows {
                table: T,
                rows: Arc::new(Updates {
                    fields: fields(dropped),
                    types: types(dropped),
                    ids: vec![RowId(1)],
                    values: vec![value; 6 - dropped as usize],
                }),
            };
            let long = Value::Text("x".repeat(100_000));
            let mut ops = vec![insert(1), update(0, long), insert(2)];
            let gone = (1..=drops).map(|id| Op::Change(Change::DropColumn(T, FieldId(id))));
            ops.extend(gone);
            ops.push(update(drops, Value::Null));

            let path = Path::new("/db").join(LOG);
            let mut log = sim.read(&path).unwrap();
            let (_, _, previous) = open_frame(&log[HEADER_END as usize..]).unwrap();
            let frame = Frame {
                transaction: TransactionId([2; 16]),
                revision: Revision(2),
                catalog_version: version + u64::from(drops),
                stamp: Some(Stamp {
                    maintenance: false,
                    commit_time: 1 << 60,
                }),
                ops,
            };
            log.extend(boundsdb_wal::encode(&frame, previous).unwrap().0);
            sim.put(&path, &log);
            let vfs = Arc::new(sim.clone());
            let store = Store::open(vfs, Path::new("/db"), Default::default()).unwrap();

            // The table; the two inserted rows in their one block; the last image.
            let width = u64::from(6 - drops);
            let catalog = 256 * (1 + width) + 1 + 2 * width;
            let block = 320 + 16 * width;
            let held = catalog + (block + 2 * 32 * width) + (block + 64 + 32 * width);
            assert_eq!(store.root().bytes(), held, "{drops} drops");
        }
    }

    /// The key that row 2 is given waits until the frame ends, and until then it is row 1's.
    #[test]
    fn only_the_row_that_holds_a_key_takes_it_out() {
        const T: TableId = TableId(1);
        let written = || {
            let sim = Sim::new();
            let store = created(&sim);
            let mut create = table_of_one();
            if let Change::CreateTable { table, .. } = &mut create {
                table.keys.push(Key {
                    id: ConstraintId(2),
                    primary: false,
                    fields: vec![FieldId(1)],
                });
            }
            let mut staged = Staged::new(&store.root());
            staged.change(create).unwrap();
            let mut rows = [1, 2].into_iter().map(|key| Ok(vec![Value::BigInt(key)]));
            staged.insert(T, &mut rows, &mut |_| Ok(())).unwrap();
            store.commit(TransactionId([1; 16]), staged).unwrap();
            (sim, store)
        };
        let (_, plain) = written();
        let mut staged = Staged::new(&plain.root());
        let image = vec![(RowId(2), vec![Value::Null])];
        staged.update(T, image, &mut |_| Ok(())).unwrap();
        plain.commit(TransactionId([2; 16]), staged).unwrap();

        let (sim, store) = written();
        let version = store.root().catalog().version();
        drop(store);
        let update = |value| Op::UpdateRows {
            table: T,
            rows: Arc::new(Updates {
                fields: vec![FieldId(1)],
                types: vec![DataType::BigInt],
                ids: vec![RowId(2)],
                values: vec![value],
            }),
        };
        let path = Path::new("/db").join(LOG);
        let mut log = sim.read(&path).unwrap();
        let (_, _, previous) = open_frame(&log[HEADER_END as usize..]).unwrap();
        let frame = Frame {
            transaction: TransactionId([2; 16]),
            revision: Revision(2),
            catalog_version: version,
            stamp: Some(Stamp {
                maintenance: false,
                commit_time: 1 << 60,
            }),
            ops: vec![update(Value::BigInt(1)), update(Value::Null)],
        };
        log.extend(boundsdb_wal::encode(&frame, previous).unwrap().0);
        sim.put(&path, &log);
        let vfs = Arc::new(sim.clone());
        let store = Store::open(vfs, Path::new("/db"), Default::default()).unwrap();

        let root = store.root();
        assert_eq!(root.bytes(), plain.root().bytes());
        let one = [Value::BigInt(1)];
        let found = root.lookup(T, &[FieldId(1)], &one, root.revision());
        assert_eq!(found.unwrap().map(|row| row.id), Some(RowId(1)));
        let mut rows = [Ok(one.to_vec())].into_iter();
        let refused = Staged::new(&root).insert(T, &mut rows, &mut |_| Ok(()));
        assert_eq!(refused.unwrap_err().code, ErrorCode::ConstraintViolation);
        // A delete of the row that holds it takes it out.
        let mut staged = Staged::new(&root);
        staged.delete(T, &[RowId(1)]).unwrap();
        let mut rows = [Ok(one.to_vec())].into_iter();
        staged.insert(T, &mut rows, &mut |_| Ok(())).unwrap();
    }

    fn created(sim: &Sim) -> Store {
        let vfs = Arc::new(sim.clone());
        let id = DatabaseId([1; 16]);
        Store::init(vfs, Path::new("/db"), Default::default(), id).unwrap()
    }

    fn table_of_one() -> Change {
        Change::CreateTable {
            table: Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: 2,
                columns: vec![ColumnDef {
                    id: FieldId(1),
                    name: "a".into(),
                    data_type: DataType::BigInt,
                    nullable: true,
                    default: None,
                    missing: None,
                }],
                keys: Vec::new(),
                checks: Vec::new(),
            },
            next_row_id: 1,
        }
    }

    /// A frame of the wrong format for its place is refused by the open itself.
    #[test]
    fn a_log_that_mixes_the_formats_is_refused() {
        const BOOTS: [&str; 2] = ["boot-0", "boot-1"];
        let path = |name: &str| Path::new("/db").join(name);
        let refused = |sim: &Sim, why: &str| {
            let vfs = Arc::new(sim.clone());
            let opened = Store::open(vfs, Path::new("/db"), Default::default());
            let error = opened.err().unwrap_or_else(|| panic!("opened: {why}"));
            assert_eq!(error.code, ErrorCode::Corrupt, "{error}");
            assert!(error.message.contains(why), "{why}: {error}");
        };
        let files = |sim: &Sim, names: [&str; 2]| names.map(|n| (n.to_owned(), sim.read(&path(n))));
        let restore = |sim: &Sim, saved: &[(String, Option<Vec<u8>>); 2]| {
            for (name, bytes) in saved {
                sim.put(&path(name), bytes.as_ref().unwrap());
            }
        };

        // A 1.0 store, and the same after its first commit, which makes it 1.1.
        let sim = Sim::new();
        let store = created(&sim);
        let boots = files(&sim, BOOTS);
        let records = files(&sim, FRONTIER);
        let mut staged = Staged::new(&store.root());
        staged.change(table_of_one()).unwrap();
        store.commit(TransactionId([1; 16]), staged).unwrap();
        drop(store);
        let log = sim.read(&path(LOG)).unwrap();

        // 1.0 slots and a 1.1 frame that the records have.
        let below = sim.crash(None);
        restore(&below, &boots);
        for name in FRONTIER {
            let mut record = Frontier::decode(&below.read(&path(name)).unwrap()).unwrap();
            record.log_segment = 0;
            below.put(&path(name), &record.encode());
        }
        refused(&below, "a frame of format 1.1 is in a 1.0 store");
        // The same frame beyond the records, whole or torn: never a torn tail.
        for length in [log.len(), log.len() - 3] {
            let beyond = sim.crash(None);
            restore(&beyond, &boots);
            restore(&beyond, &records);
            beyond.put(&path(LOG), &log[..length]);
            refused(&beyond, "a 1.1 frame in a 1.0 store");
        }

        // A frame of 1.0 after one of 1.1.
        let (_, header, previous) = boundsdb_wal::decode(&log[96..]).unwrap();
        let rename = Op::Change(Change::RenameTable(TableId(1), "u".into()));
        let frame = Frame {
            transaction: TransactionId([2; 16]),
            revision: Revision(2),
            catalog_version: header.catalog_version + 1,
            stamp: None,
            ops: vec![rename],
        };
        let (bytes, _) = boundsdb_wal::encode(&frame, previous).unwrap();
        let later = sim.crash(None);
        later.put(&path(LOG), &[log.clone(), bytes].concat());
        refused(&later, "a frame of format 1.0 follows one of 1.1");

        // An operation of 1.1 in a frame of 1.0.
        let sim = Sim::new();
        drop(created(&sim));
        let mut log = sim.read(&path(LOG)).unwrap();
        let (_, previous) = LogHeader::decode(&log).unwrap();
        let column = ColumnDef {
            id: FieldId(2),
            name: "b".into(),
            data_type: DataType::BigInt,
            nullable: true,
            default: None,
            missing: None,
        };
        let add = Change::AddColumn {
            table: TableId(1),
            column,
        };
        let frame = Frame {
            transaction: TransactionId([1; 16]),
            revision: Revision(1),
            catalog_version: 2,
            stamp: None,
            ops: vec![Op::Change(table_of_one()), Op::Change(add)],
        };
        log.extend(boundsdb_wal::encode(&frame, previous).unwrap().0);
        sim.put(&path(LOG), &log);
        refused(&sim, "a frame of format 1.0 holds a later operation");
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
                stamp: None,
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
            let max = limits::MAX_HELD_BYTES;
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
