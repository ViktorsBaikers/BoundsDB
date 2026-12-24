//! The checkpoint file: the whole state at one revision, so that an open
//! applies only the frames after it.

use std::io::{self, ErrorKind};
use std::ops::Range;
use std::path::Path;

use boundsdb_catalog::{Change, Table};
use boundsdb_types::{DatabaseId, Error, ErrorCode, Revision, Sha256, TransactionId, limits};
use boundsdb_wal::{FRONTIER_BYTES, LOG_HEADER_BYTES, MAX_BATCH, Op, RowBlock, field, ops};

use crate::boot::{BOOT_BYTES, Boot};
use crate::commit::{REPLACED, ends_with};
use crate::open::{
    BOOT, FRONTIER, LOG, TMP_BOOT, boot_slot, corrupt, frontier_record, names_checkpoint, probe,
    remove_if_there, replace, space_advice, sync_dir, unreadable, write_error,
};
use crate::replay::{Identities, Mark, from_checkpoint};
use crate::settled::PLACE;
use crate::vfs::keep_owner_and_mode;
use crate::{Root, Store, Vfs, VfsFile};

const MAGIC: &[u8; 8] = b"BNDSCKPT";
const HEADER_BYTES: usize = 96;
/// The digest that ends the file.
const TRAILER_BYTES: u64 = 32;
pub(crate) const PREFIX: &str = "checkpoint-";
pub(crate) const TMP_CHECKPOINT: &str = "tmp-checkpoint";

pub(crate) fn name(generation: u64) -> String {
    format!("{PREFIX}{generation:016x}")
}

/// Rows that go into one `InsertRows`: ranges of rows of stored blocks, whose
/// row IDs follow each other.
struct Chunk<'a> {
    first_row_id: u64,
    rows: usize,
    bytes: usize,
    pieces: Vec<(&'a RowBlock, Range<usize>)>,
}

/// Where the live columns of `table` stand in the rows of `block`.
fn positions(table: &Table, block: &RowBlock) -> Result<Vec<usize>, Error> {
    let live = table.columns.iter().map(|column| {
        let at = block.fields.binary_search(&column.id);
        at.map_err(|_| Error::new(ErrorCode::Corrupt, "a row lacks a column of its table"))
    });
    live.collect()
}

/// The rows of a table as full blocks, so that loading them never charges more
/// than the blocks that the writer held.
fn chunks<'a>(root: &'a Root, table: &Table) -> Result<Vec<Chunk<'a>>, Error> {
    let header = RowBlock::header_len(table.columns.len());
    let mut chunks: Vec<Chunk<'a>> = Vec::new();
    for block in root.blocks(table.id) {
        let at = positions(table, block)?;
        for (index, row) in block.values.chunks_exact(block.fields.len()).enumerate() {
            let size: usize = at.iter().map(|&p| row[p].encoded_len()).sum();
            let id = block.first_row_id + index as u64;
            let full = chunks.last().is_none_or(|chunk| {
                chunk.rows == MAX_BATCH
                    || chunk.first_row_id + chunk.rows as u64 != id
                    || header + chunk.bytes + size > limits::MAX_TRANSACTION_BYTES
            });
            if full {
                chunks.push(Chunk {
                    first_row_id: id,
                    rows: 0,
                    bytes: 0,
                    pieces: Vec::new(),
                });
            }
            let chunk = chunks.last_mut().expect("one was pushed");
            chunk.rows += 1;
            chunk.bytes += size;
            match chunk.pieces.last_mut() {
                Some((last, rows)) if std::ptr::eq(*last, &**block) => rows.end = index + 1,
                _ => chunk.pieces.push((block, index..index + 1)),
            }
        }
    }
    Ok(chunks)
}

/// The file being written and the digest of what went into it.
struct Out<'a> {
    file: &'a dyn VfsFile,
    at: u64,
    digest: Sha256,
}

impl Out<'_> {
    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_at(bytes, self.at)?;
        self.at += bytes.len() as u64;
        self.digest.update(bytes);
        Ok(())
    }

    fn op(&mut self, op: &Op) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(ops::encoded_len(op));
        ops::encode_op(op, &mut bytes);
        self.put(&bytes)
    }

    /// The `InsertRows` of one chunk with the values of the live columns only,
    /// encoded from where they are stored.
    fn rows(&mut self, table: &Table, chunk: &Chunk<'_>) -> io::Result<()> {
        let columns = table.columns.iter().map(|c| (c.id, c.data_type));
        let mut bytes = Vec::new();
        let (first, rows) = (chunk.first_row_id, chunk.rows);
        ops::encode_rows_prefix(table.id, first, columns, rows, chunk.bytes, &mut bytes);
        for (block, rows) in &chunk.pieces {
            let at = positions(table, block).map_err(invalid)?;
            let width = block.fields.len();
            let rows = &block.values[rows.start * width..rows.end * width];
            for row in rows.chunks_exact(width) {
                at.iter().for_each(|&p| row[p].encode(&mut bytes));
                if bytes.len() >= PIECE {
                    self.put(&bytes)?;
                    bytes.clear();
                }
            }
        }
        self.put(&bytes)
    }
}

/// The bytes that a checkpoint is written and read in.
pub(crate) const PIECE: usize = 1 << 20;

fn invalid(error: Error) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, error.message)
}

/// Writes the checkpoint that `slot` will name into `file` and fills in its
/// length and digest. `identities` are in ascending revision.
fn encode(
    file: &dyn VfsFile,
    slot: &mut Boot,
    end: Mark,
    root: &Root,
    identities: &[(TransactionId, Revision)],
) -> io::Result<()> {
    let catalog = root.catalog();
    let mut tables = Vec::new();
    let mut count = 1 + identities.len().div_ceil(MAX_BATCH);
    for table in catalog.tables() {
        let chunks = chunks(root, table).map_err(invalid)?;
        count += 1 + chunks.len();
        tables.push((table, chunks));
    }

    let mut header = [0; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    header[16..32].copy_from_slice(&slot.database_id.0);
    header[32..40].copy_from_slice(&slot.generation.to_le_bytes());
    header[40..48].copy_from_slice(&end.revision.0.to_le_bytes());
    header[48..56].copy_from_slice(&end.log_end.to_le_bytes());
    header[56..64].copy_from_slice(&(count as u64).to_le_bytes());
    header[64..96].copy_from_slice(&end.digest);

    let mut out = Out {
        file,
        at: 0,
        digest: Sha256::new(),
    };
    out.put(&header)?;
    out.op(&Op::Counters {
        next_object_id: catalog.next_object_id(),
        catalog_version: catalog.version(),
    })?;
    for (table, chunks) in tables {
        out.op(&Op::Change(Change::CreateTable {
            table: Table::clone(table),
            next_row_id: root.next_row_id(table.id),
        }))?;
        for chunk in &chunks {
            out.rows(table, chunk)?;
        }
    }
    for pairs in identities.chunks(MAX_BATCH) {
        out.op(&Op::Identities(pairs.to_vec()))?;
    }
    let digest = out.digest.finish();
    file.write_at(&digest, out.at)?;
    slot.checkpoint_revision = end.revision;
    slot.checkpoint_length = out.at + TRAILER_BYTES;
    slot.checkpoint_digest = digest;
    Ok(())
}

/// The state of a checkpoint and where it stands in the log.
pub(crate) type Loaded = (Mark, Option<(Root, Identities)>);

/// Verifies the file `name`, which holds what `slot` names, and with
/// `max_bytes` loads its state.
pub(crate) fn load(
    vfs: &dyn Vfs,
    dir: &Path,
    name: &str,
    slot: &Boot,
    max_bytes: Option<u64>,
) -> Result<Loaded, Error> {
    let name = name.to_owned();
    let bad = |what: &str| corrupt(&name, what);
    let failed = |error: io::Error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::InvalidData | ErrorKind::UnexpectedEof => {
            corrupt(&name, error)
        }
        _ => unreadable(dir, &name, error),
    };
    let file = vfs.open(&dir.join(&name)).map_err(failed)?;
    let length = file.length().map_err(failed)?;
    if length != slot.checkpoint_length || length < HEADER_BYTES as u64 + TRAILER_BYTES {
        return Err(bad("has the wrong length"));
    }
    let end = length - TRAILER_BYTES;

    // The digest first, in pieces, so that nothing of a damaged file is decoded.
    let mut digest = Sha256::new();
    let mut piece = vec![0; end.min(PIECE as u64) as usize];
    let mut at = 0;
    while at < end {
        let size = (end - at).min(piece.len() as u64) as usize;
        file.read_at(&mut piece[..size], at).map_err(failed)?;
        digest.update(&piece[..size]);
        at += size as u64;
    }
    let digest = digest.finish();
    let mut trailer = [0; TRAILER_BYTES as usize];
    file.read_at(&mut trailer, end).map_err(failed)?;
    if digest != trailer || digest != slot.checkpoint_digest {
        return Err(bad("does not match its digest"));
    }

    let mut header = [0; HEADER_BYTES];
    file.read_at(&mut header, 0).map_err(failed)?;
    let number = |at| u64::from_le_bytes(field(&header, at));
    if !header.starts_with(MAGIC)
        || number(8) != 0
        || DatabaseId(field(&header, 16)) != slot.database_id
        || number(32) != slot.generation
        || Revision(number(40)) != slot.checkpoint_revision
        || number(40) == 0
        || number(40) > limits::MAX_COMMITS
        || number(48) < LOG_HEADER_BYTES as u64
    {
        return Err(bad("has a header that does not fit its boot slot"));
    }
    let mark = Mark {
        revision: Revision(number(40)),
        log_end: number(48),
        digest: field(&header, 64),
    };
    let Some(max_bytes) = max_bytes else {
        return Ok((mark, None));
    };

    let mut left = number(56);
    let mut at = HEADER_BYTES as u64;
    let stored = std::iter::from_fn(|| {
        if left == 0 {
            return None;
        }
        left -= 1;
        Some(read_op(&*file, &mut at, end).map_err(|error| match error {
            ReadError::Io(error) => failed(error),
            ReadError::Op(error) => error,
        }))
    });
    let state = from_checkpoint(stored, mark.revision, max_bytes).map_err(|error| {
        match error.code {
            ErrorCode::IoError => error,
            // A limit that a file passes is damage.
            _ => bad(&error.message),
        }
    })?;
    if left != 0 || at != end {
        return Err(bad("holds bytes that are no operation"));
    }
    Ok((mark, Some(state)))
}

enum ReadError {
    Io(io::Error),
    Op(Error),
}

/// The operation at `at`, which ends by `end`.
fn read_op(file: &dyn VfsFile, at: &mut u64, end: u64) -> Result<Op, ReadError> {
    let cut = || ReadError::Op(Error::new(ErrorCode::Corrupt, "an operation is cut short"));
    let mut head = [0; 5];
    if end - *at < head.len() as u64 {
        return Err(cut());
    }
    file.read_at(&mut head, *at).map_err(ReadError::Io)?;
    let length = u64::from(u32::from_le_bytes(field(&head, 1)));
    if length > limits::MAX_TRANSACTION_BYTES as u64 || length > end - *at - 5 {
        return Err(cut());
    }
    let mut bytes = vec![0; 5 + length as usize];
    file.read_at(&mut bytes, *at).map_err(ReadError::Io)?;
    *at += bytes.len() as u64;
    let mut found = ops::decode_ops(&bytes, 1).map_err(ReadError::Op)?;
    found.pop().ok_or_else(cut)
}

impl Store {
    /// Whether the files at the path say what an open asks of the boot slots, the
    /// frontier records, the checkpoints and the end of the log: `rm` or `mv` can
    /// have removed some and not yet `LOCK`, or another program replaced them.
    fn is_whole(&self, end: &Mark) -> bool {
        let vfs = &*self.vfs;
        let open = |file: &str| vfs.open(&self.dir.join(file));
        // The generation of a slot of this database whose checkpoint is all there.
        let slot = |index: usize| {
            let (bytes, length) = probe(vfs, &self.dir, BOOT[index], BOOT_BYTES).ok()??;
            let slot = boot_slot(&bytes, length, index)
                .filter(|slot| slot.database_id == self.database_id)?;
            let there = !names_checkpoint(&slot)
                || open(&name(slot.generation))
                    .and_then(|file| file.length())
                    .is_ok_and(|length| length == slot.checkpoint_length);
            there.then_some(slot.generation)
        };
        let record = |index: usize| {
            let (bytes, length) = probe(vfs, &self.dir, FRONTIER[index], FRONTIER_BYTES).ok()??;
            frontier_record(&bytes, length, index, self.database_id)
        };
        let slots = matches!((slot(0), slot(1)), (Some(a), Some(b)) if a.abs_diff(b) == 1);
        let records = match (record(0), record(1)) {
            (Some(a), Some(b)) if a.sequence.abs_diff(b.sequence) == 1 => {
                let newer = if a.sequence > b.sequence { a } else { b };
                (newer.log_end, newer.frame_digest) == (end.log_end, end.digest)
            }
            _ => false,
        };
        slots
            && records
            && open(LOG)
                .and_then(|log| ends_with(&*log, end.log_end, &end.digest))
                .is_ok_and(|held| held)
    }

    /// Writes the state at the newest revision so that opening replays less.
    pub fn checkpoint(&self) -> Result<Revision, Error> {
        let mut writer = self.writer();
        if writer.read_only {
            let message = "writes stopped after an earlier failed commit or checkpoint";
            return Err(Error::new(ErrorCode::ReadOnly, message));
        }
        let root = self.root();
        if root.revision() <= writer.checkpoint_revision {
            return Ok(root.revision());
        }
        let mut identities: Vec<(TransactionId, Revision)> =
            writer.identities.iter().map(|(&id, &r)| (id, r)).collect();
        identities.sort_unstable_by_key(|&(_, revision)| revision);
        let mut slot = Boot {
            database_id: self.database_id,
            generation: writer.generation + 1,
            checkpoint_revision: Revision(0),
            checkpoint_length: 0,
            checkpoint_digest: [0; 32],
        };
        let end = Mark {
            revision: root.revision(),
            log_end: writer.log_end,
            digest: writer.digest,
        };
        let vfs = &*self.vfs;
        let (temporary, name) = (self.dir.join(TMP_CHECKPOINT), name(slot.generation));
        let failed = |what: String| {
            let held = &self.vfs.held;
            let mut message = format!("cannot write the checkpoint: {what}");
            let dir = held.dir.display();
            // Looked at now: a database that was moved away can lack reported commits.
            if self.is_whole(&end) {
                message += &format!(
                    "; every commit reported so far is saved in {dir}, so do not run it there again"
                );
            } else if !what.contains(held.next) {
                message += &format!(
                    "; the database in {dir} is no longer all there, or that cannot be checked; \
                     if nothing was moved, replaced or removed, correct the cause, open it again \
                     and look up there the identity of each commit before running any of them \
                     again; otherwise, {}",
                    held.next
                );
            }
            Error::new(ErrorCode::IoError, message)
        };
        // Asked before anything changes: a checkpoint beside another log would report nothing.
        let asked = vfs
            .open(&self.dir.join(LOG))
            .and_then(|log| ends_with(&*log, end.log_end, &end.digest))
            .and_then(|whole| match whole {
                true => Ok(()),
                false => Err(io::Error::other(REPLACED)),
            });
        if let Err(error) = asked {
            return Err(failed(format!("{error}{}", space_advice(&error))));
        }
        // A leftover is removed, not truncated: a link there must not redirect.
        let written = remove_if_there(vfs, &temporary)
            .and_then(|()| vfs.create_private(&temporary))
            .and_then(|file| {
                // The mode of the log, whose content this repeats.
                keep_owner_and_mode(vfs, &*file, &self.dir.join(LOG))?;
                encode(&*file, &mut slot, end, &root, &identities)?;
                file.sync()
            });
        if let Err(error) = written {
            // It can hold the space that the next writes need.
            if remove_if_there(vfs, &temporary).is_ok() {
                // The directory holds what it held before.
                writer.wrote.insert(PLACE.into());
            }
            return Err(failed(format!("{error}{}", space_advice(&error))));
        }

        // From the first rename on, a failure stops writes until the next open.
        writer.read_only = true;
        let published = vfs
            .rename(&temporary, &self.dir.join(&name))
            .map_err(|error| {
                let message = format!("{error}{}", space_advice(&error));
                Error::new(ErrorCode::IoError, message)
            })
            .and_then(|()| sync_dir(vfs, &self.dir))
            .and_then(|()| load(vfs, &self.dir, &self::name(slot.generation), &slot, None))
            .and_then(|_| {
                let current = BOOT[(slot.generation % 2) as usize];
                replace(vfs, &self.dir, TMP_BOOT, current, &slot.encode())
            })
            .and_then(|()| {
                // The slot just replaced named the checkpoint of two generations ago.
                let Some(old) = slot.generation.checked_sub(2) else {
                    return Ok(());
                };
                let old = self.dir.join(self::name(old));
                remove_if_there(vfs, &old)
                    .map_err(|error| write_error(format!("remove {}", old.display()), error))
            });
        published.map_err(|error| {
            let step = "writes stop until the database is reopened";
            failed(format!("{}; {step}", error.message))
        })?;
        writer.generation = slot.generation;
        writer.checkpoint_revision = end.revision;
        writer.checkpoint_end = end.log_end;
        let current = BOOT[(slot.generation % 2) as usize];
        let written = [current, PLACE].map(String::from);
        writer.wrote.extend(written);
        writer.wrote.insert(self::name(slot.generation));
        writer.read_only = false;
        Ok(end.revision)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use boundsdb_catalog::ColumnDef;
    use boundsdb_types::{DataType, FieldId, TableId, Value, sha256};
    use boundsdb_wal::{FRAME_HEADER_BYTES, FrameHeader, Frontier, LogHeader, frame};

    use super::*;
    use crate::Staged;
    use crate::open::FRONTIER;
    use crate::sim::Sim;

    const T: TableId = TableId(1);

    fn path(name: &str) -> PathBuf {
        Path::new("/db").join(name)
    }

    fn open(sim: &Sim) -> Result<Store, Error> {
        Store::open(Arc::new(sim.clone()), Path::new("/db"), Default::default())
    }

    fn change(store: &Store, id: u8, change: Change) {
        let mut staged = Staged::new(&store.root());
        staged.change(change).unwrap();
        store.commit(TransactionId([id; 16]), staged).unwrap();
    }

    fn insert(store: &Store, id: u8, rows: impl Iterator<Item = Vec<Value>>) {
        let mut staged = Staged::new(&store.root());
        staged
            .insert(T, &mut rows.map(Ok), &mut |_| Ok(()))
            .unwrap();
        store.commit(TransactionId([id; 16]), staged).unwrap();
    }

    /// A new store whose revision 1 is table `t`: a BIGINT column and then TEXT ones,
    /// or INTEGER for the name `int`.
    fn created(columns: &[&str]) -> (Sim, Store) {
        let sim = Sim::new();
        let vfs = Arc::new(sim.clone());
        let id = DatabaseId([1; 16]);
        let store = Store::init(vfs, Path::new("/db"), Default::default(), id).unwrap();
        let columns: Vec<ColumnDef> = (1..)
            .zip(columns)
            .map(|(id, name)| ColumnDef {
                id: FieldId(id),
                name: (*name).into(),
                data_type: match (id, *name) {
                    (1, _) => DataType::BigInt,
                    (_, "int") => DataType::Integer,
                    _ => DataType::Text,
                },
                nullable: true,
            })
            .collect();
        let table = Table {
            id: T,
            name: "t".into(),
            next_field_id: columns.len() as u32 + 1,
            columns,
            keys: Vec::new(),
            checks: Vec::new(),
        };
        let next_row_id = 1;
        change(&store, 1, Change::CreateTable { table, next_row_id });
        (sim, store)
    }

    #[test]
    fn a_checkpoint_keeps_every_row_across_blocks_drops_and_flushes() {
        let (sim, store) = created(&["a", "gone", "b"]);
        let text = |n: i64| match n % 7 {
            0 => Value::Null,
            _ => Value::Text(format!("text {n:020}")),
        };
        let wide = |n| vec![Value::BigInt(n), Value::Text("gone".into()), text(n)];
        let narrow = |n| vec![Value::BigInt(n), text(n)];
        // Past one `InsertRows`, so that a stored block is cut inside.
        let bulk = |n| vec![Value::BigInt(n), Value::Null];
        // Past one piece, with few rows.
        let heavy = |n| vec![Value::BigInt(n), Value::Text("h".repeat(200_000))];
        let end = MAX_BATCH as i64 + 100;
        insert(&store, 2, (0..3).map(wide));
        insert(&store, 3, (3..7).map(wide));
        change(&store, 4, Change::DropColumn(T, FieldId(2)));
        insert(&store, 5, (7..12).map(narrow));
        insert(&store, 6, (12..end).map(bulk));
        insert(&store, 7, (end..end + 8).map(heavy));
        store.checkpoint().unwrap();
        drop(store);

        let root = open(&sim).unwrap().root();
        let found: Vec<Vec<Value>> = root.rows(T).map(|row| row.values.to_vec()).collect();
        let expected: Vec<Vec<Value>> = (0..12)
            .map(narrow)
            .chain((12..end).map(bulk))
            .chain((end..end + 8).map(heavy))
            .collect();
        assert_eq!(found.len(), expected.len());
        assert!(found == expected);
        let file = sim.read(&path(&name(2))).unwrap();
        assert!(file.len() > 2 * PIECE);
        let digest = &file[file.len() - TRAILER_BYTES as usize..];
        let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            digest,
            "e11cc3d32ac422668021c2151e109a6483dc9f79208c95520846bad91f893190"
        );
    }

    #[test]
    fn a_checkpoint_cuts_rows_at_the_byte_limit_of_one_operation() {
        let (sim, store) = created(&["a", "int", "b"]);
        let text = Value::Text("v".repeat(limits::MAX_VALUE_BYTES));
        // The last row is short, so that the rows alone are one byte under the limit
        // and only the header of the operation passes it.
        let short = Value::Text("v".repeat(limits::MAX_VALUE_BYTES - 1217));
        let row = |n: i32| {
            let text = if n == 63 { &short } else { &text };
            vec![Value::BigInt(n.into()), Value::Integer(n), text.clone()]
        };
        // Two commits that fit alone.
        let half = (limits::MAX_TRANSACTION_BYTES / limits::MAX_VALUE_BYTES / 2) as i32;
        insert(&store, 2, (0..half).map(row));
        insert(&store, 3, (half..2 * half).map(row));
        store.checkpoint().unwrap();
        drop(store);

        let root = open(&sim).unwrap().root();
        assert_eq!(root.rows(T).count(), 2 * half as usize);
        for (n, found) in (0..).zip(root.rows(T)) {
            assert!(found.values.to_vec() == row(n), "row {n}");
        }
    }

    /// Rewrites the store, with valid digests, as if `version` were the catalog
    /// version after its first commit.
    fn forge(sim: &Sim, version: u64) {
        let log = sim.read(&path(LOG)).unwrap();
        let mut forged = log[..LOG_HEADER_BYTES].to_vec();
        let mut digests = vec![LogHeader::decode(&forged).unwrap().1];
        let mut at = LOG_HEADER_BYTES;
        while at < log.len() {
            let mut header = FrameHeader::decode(&log[at..at + FRAME_HEADER_BYTES]).unwrap();
            let end = at + header.frame_length() as usize;
            let (_, body, _) = frame::open_frame(&log[at..end]).unwrap();
            header.catalog_version = version.wrapping_add(header.catalog_version - 1);
            header.previous_digest = digests[digests.len() - 1];
            let (bytes, digest) = frame::seal_frame(&header, body);
            forged.extend(bytes);
            digests.push(digest);
            at = end;
        }
        sim.put(&path(LOG), &forged);
        for slot in FRONTIER.map(path) {
            let mut record = Frontier::decode(&sim.read(&slot).unwrap()).unwrap();
            record.frame_digest = digests[record.revision.0 as usize];
            sim.put(&slot, &record.encode());
        }
        for slot in BOOT.map(path) {
            let mut boot = Boot::decode(&sim.read(&slot).unwrap()).unwrap();
            if boot.checkpoint_length == 0 {
                continue;
            }
            let file = path(&name(boot.generation));
            let mut bytes = sim.read(&file).unwrap();
            let end = bytes.len() - TRAILER_BYTES as usize;
            // The counters come first: tag, length, next object ID and the version.
            bytes[HEADER_BYTES + 9..HEADER_BYTES + 17].copy_from_slice(&version.to_le_bytes());
            bytes[64..96].copy_from_slice(&digests[boot.checkpoint_revision.0 as usize]);
            boot.checkpoint_digest = sha256(&bytes[..end]);
            bytes[end..].copy_from_slice(&boot.checkpoint_digest);
            sim.put(&file, &bytes);
            sim.put(&slot, &boot.encode());
        }
    }

    #[test]
    fn a_catalog_version_past_any_store_is_corrupt() {
        // Without and with a frame after the checkpoint that changes the catalog.
        for replayed in [false, true] {
            let (sim, store) = created(&["a"]);
            store.checkpoint().unwrap();
            if replayed {
                change(&store, 2, Change::RenameTable(T, "u".into()));
            }
            drop(store);
            let forged = |version| {
                let disk = sim.crash(None);
                forge(&disk, version);
                disk
            };
            for version in [u64::MAX / 2 + 1, u64::MAX] {
                let error = open(&forged(version)).err().expect("a refusal");
                let found = (error.code, error.detail("file"));
                let file = name(2);
                assert_eq!(found, (ErrorCode::Corrupt, Some(&*file)), "{error}");
                assert!(error.message.contains("catalog version"), "{error}");
            }
            let store = open(&forged(u64::MAX / 2)).unwrap();
            change(&store, 3, Change::RenameTable(T, "v".into()));
        }
    }
}
