//! The commit steps. Nothing is reported before the log and then the frontier
//! are durable.

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use boundsdb_types::{Digest, Error, ErrorCode, Revision, TransactionId, limit_exceeded};
use boundsdb_wal::{Frame, Frontier, HistoryOp, Op, Stamp, frame::FRAME_TRAILER_BYTES};

use crate::boot::Boot;
use crate::open::{
    BOOT, FRONTIER, HEADER_END, LOG, TMP_BOOT, remove_if_there, space_advice, sync_dir, write_error,
};
use crate::replay::{Identities, apply};
use crate::root::Source;
use crate::settled::PLACE;
use crate::vfs::{keep_owner_and_mode, moved};
use crate::{Root, Staged, Store, Vfs, VfsFile, fence};

/// What the next commit builds on. Guarded by the writer mutex.
pub(crate) struct Writer {
    pub log_end: u64,
    /// The end of the log at the newest checkpoint.
    pub checkpoint_end: u64,
    /// The revision of the newest checkpoint, 0 without one.
    pub checkpoint_revision: Revision,
    /// The generation of the newest boot slot.
    pub generation: u64,
    /// The sequence of the newest frontier record.
    pub sequence: u64,
    /// The digest that the next frame follows.
    pub digest: Digest,
    pub identities: Identities,
    /// Set after a failed or uncertain write, until the store is opened again.
    pub read_only: bool,
    /// The identity of the commit that failed once its write had begun.
    pub uncertain: Option<TransactionId>,
    /// What this store wrote since it opened, for the note at its drop.
    pub wrote: BTreeSet<String>,
    /// The open handled a file in place on a full disk.
    pub in_place: bool,
    /// Writes stopped, but the log was cut back to its committed end and synced.
    pub cut_back: bool,
    /// Whether the store is of format 1.1: then a boot slot on disk is.
    pub history: bool,
    /// The boot slots, each at its index.
    pub boots: [Boot; 2],
}

const RETRY: &str = "reopen, look up the identity, and retry only what is not committed";
/// What a log that does not end as the store holds it is.
pub(crate) const REPLACED: &str =
    "the log was cut short, damaged or replaced while the database was in use";

/// Whether the log reaches `log_end` and holds `digest` there, the one that ends
/// what is committed.
pub(crate) fn ends_with(log: &dyn VfsFile, log_end: u64, digest: &Digest) -> io::Result<bool> {
    if log.length()? < log_end {
        return Ok(false);
    }
    // An end marker follows the digest of a frame; the header ends with its own.
    let back = match log_end {
        HEADER_END => digest.len(),
        _ => FRAME_TRAILER_BYTES,
    };
    let mut found: Digest = [0; 32];
    log.read_at(&mut found, log_end - back as u64)?;
    Ok(found == *digest)
}

fn io_failed(step: &str, error: io::Error) -> Error {
    let advice = match space_advice(&error) {
        "" => "; ".into(),
        first => format!("{first}, then "),
    };
    let message = format!("cannot {step}: {error}{advice}{RETRY}");
    Error::new(ErrorCode::IoError, message)
}

/// A failure before the first write of a commit.
fn unwritten(step: &str, error: io::Error) -> Error {
    let advice = space_advice(&error);
    let message = format!("cannot {step}: {error}{advice}; this transaction was not committed");
    Error::new(ErrorCode::IoError, message)
}

fn uncertain(step: &str, error: io::Error) -> Error {
    let advice = space_advice(&error);
    let message = format!("cannot {step}: {error}{advice}; the commit may or may not be durable");
    Error::new(ErrorCode::CommitUnknown, message)
}

/// The refusal of an identity that `revision` committed.
pub fn duplicate_transaction(id: TransactionId, revision: Revision) -> Error {
    let message = format!("the identity {id} is committed at revision {revision}");
    let mut error = Error::new(ErrorCode::DuplicateTransaction, message);
    error.transaction = Some(id);
    error.revision = Some(revision);
    error
}

impl Store {
    pub(crate) fn writer(&self) -> MutexGuard<'_, Writer> {
        self.writer
            .lock()
            .unwrap_or_else(|poisoned: PoisonError<_>| {
                // A panic during a commit leaves its outcome unknown.
                let mut writer: MutexGuard<'_, Writer> = poisoned.into_inner();
                writer.read_only = true;
                writer
            })
    }

    /// Makes the staged changes the next revision, durably, or reports why not.
    pub fn commit(&self, id: TransactionId, staged: Staged) -> Result<Revision, Error> {
        self.append(id, staged).map_err(|mut error| {
            error.transaction = Some(id);
            error
        })
    }

    fn append(&self, id: TransactionId, staged: Staged) -> Result<Revision, Error> {
        let mut writer = self.writer();
        if writer.read_only {
            let message = "writes stopped after an earlier failed commit or checkpoint";
            return Err(Error::new(ErrorCode::ReadOnly, message));
        }
        if let Some(&revision) = writer.identities.get(&id) {
            return Err(duplicate_transaction(id, revision));
        }
        let current = self.root();
        // A maintenance frame changes nothing that a session read.
        if staged.base() < current.last_transaction() {
            let message = format!(
                "another session committed revision {} after this one began at {}",
                current.revision(),
                staged.base()
            );
            let mut error = Error::new(ErrorCode::SerializationConflict, message);
            error.revision = Some(current.revision());
            return Err(error);
        }
        if current.revision().0 >= self.limits.max_commits {
            return Err(limit_exceeded("MAX_COMMITS", self.limits.max_commits));
        }
        let revision = Revision(current.revision().0 + 1);
        let time = micros(self.vfs.now()).max(current.last_time());
        // The next state, made before the first write and as a replay makes it.
        let mut ops = staged.into_ops();
        let mut root = Root::clone(&current);
        root.draft = true;
        for op in &ops {
            apply(&mut root, op.clone(), Source::Net)?;
        }
        root.finish()?;
        let fences = fence::affected(&current, &ops)?;
        if !fences.is_empty() {
            let op = Op::History(HistoryOp::FenceGrants(fences));
            apply(&mut root, op.clone(), Source::Net)?;
            ops.push(op);
        }
        root.seal(revision, id, Some(time), false);
        let frame = Frame {
            transaction: id,
            revision,
            catalog_version: root.catalog().version(),
            stamp: Some(Stamp {
                maintenance: false,
                commit_time: time,
            }),
            ops,
        };
        let (bytes, digest) = boundsdb_wal::encode(&frame, writer.digest)?;
        let end = writer.log_end + bytes.len() as u64;
        if end - writer.checkpoint_end > self.limits.max_log_since_checkpoint {
            return Err(limit_exceeded(
                "MAX_LOG_SINCE_CHECKPOINT",
                self.limits.max_log_since_checkpoint,
            ));
        }
        let sequence = writer.sequence + 1;
        let record = Frontier {
            database_id: self.database_id,
            sequence,
            revision,
            log_end: end,
            log_segment: 1,
            frame_digest: digest,
        };

        // Both files are opened before the first write, so a failure here is harmless.
        let open = |file: &str, step| {
            self.vfs.open(&self.dir.join(file)).map_err(|error| {
                // A file that is gone, or is no regular file any more, tells of a move or
                // removal that can have taken more.
                let error = match error.kind() {
                    ErrorKind::NotFound | ErrorKind::InvalidData => {
                        moved(&self.vfs.held.dir, self.vfs.held.next)
                    }
                    _ => error,
                };
                unwritten(step, error)
            })
        };
        let log = open(LOG, "open the log")?;
        let slot = open(FRONTIER[(sequence % 2) as usize], "open the frontier")?;
        let whole = ends_with(&*log, writer.log_end, &writer.digest)
            .map_err(|e| unwritten("read the log", e))?;
        if !whole {
            writer.read_only = true;
            let message = format!("{REPLACED}; this transaction was not committed");
            return Err(Error::new(ErrorCode::Corrupt, message).with("file", LOG));
        }
        self.activate(&mut writer)?;

        // Any failure from here stops writes until the next open.
        writer.read_only = true;
        writer.uncertain = Some(id);
        if let Err(error) = log.write_at(&bytes, writer.log_end) {
            // Only after a cut that was synced may the note vouch for the log: the next
            // commit over a range that a failed sync lost would not reach the disk.
            if log
                .truncate(writer.log_end)
                .and_then(|()| log.sync())
                .is_ok()
            {
                writer.wrote.insert(LOG.into());
                writer.cut_back = true;
            }
            return Err(io_failed("append to the log", error));
        }
        log.sync().map_err(|e| uncertain("sync the log", e))?;
        slot.write_at(&record.encode(), 0)
            .map_err(|e| uncertain("write the frontier", e))?;
        slot.sync().map_err(|e| uncertain("sync the frontier", e))?;

        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(root);
        writer.identities.insert(id, revision);
        writer.log_end = end;
        writer.digest = digest;
        writer.sequence = sequence;
        let slot = FRONTIER[(sequence % 2) as usize];
        writer.wrote.extend([LOG, slot].map(String::from));
        writer.read_only = false;
        writer.uncertain = None;
        Ok(revision)
    }

    /// Turns a 1.0 store into 1.1 before the first file that a 1.0 build would misread
    /// changes: both boot slots, the older first, then one sync of the directory.
    pub(crate) fn activate(&self, writer: &mut Writer) -> Result<(), Error> {
        if writer.history {
            return Ok(());
        }
        // A stop from here on leaves a 1.1 store with the facts it had, or one slot of each.
        writer.read_only = true;
        let vfs = &*self.vfs;
        let temporary = self.dir.join(TMP_BOOT);
        let newest = (writer.generation % 2) as usize;
        for index in [1 - newest, newest] {
            writer.boots[index].history = true;
            let path = self.dir.join(BOOT[index]);
            let bytes = writer.boots[index].encode();
            remove_if_there(vfs, &temporary)
                .and_then(|()| vfs.create_private(&temporary))
                .and_then(|file| {
                    keep_owner_and_mode(vfs, &*file, &path)?;
                    file.write_at(&bytes, 0)?;
                    file.sync()
                })
                .and_then(|()| vfs.rename(&temporary, &path))
                .map_err(|error| write_error(format!("replace {}", path.display()), error))?;
        }
        sync_dir(vfs, &self.dir)?;
        writer.history = true;
        writer
            .wrote
            .extend([BOOT[0], BOOT[1], PLACE].map(String::from));
        writer.read_only = false;
        self.upgraded();
        Ok(())
    }
}

/// Microseconds from 1970-01-01.
pub(crate) fn micros(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    use boundsdb_catalog::{Change, Check, ColumnDef, Key, Table};
    use boundsdb_types::{
        BinaryOp, ConstraintId, DataType, DatabaseId, Expr, ExprKind, FieldId, TableId, UnaryOp,
        Value,
    };

    use boundsdb_types::limits;

    use super::*;
    use crate::sim::{FAULTS, Fault, Image, Loss, Sim};
    use crate::{NoticeKind, Vfs};

    const ID: DatabaseId = DatabaseId([1; 16]);
    const ROWS: u64 = 20;
    /// The identity of the commit that is stopped or failed.
    const DOUBTFUL: u8 = 3;

    fn init(disk: &Sim) -> Result<Store, Error> {
        let vfs = Arc::new(disk.clone());
        Store::init(vfs, Path::new("/db"), Default::default(), ID)
    }

    fn open(disk: &Sim) -> Result<Store, Error> {
        Store::open(Arc::new(disk.clone()), Path::new("/db"), Default::default())
    }

    /// Identities and revisions that must be there from now on.
    type Acked = Vec<(u8, u64)>;

    /// The first commit creates a table, each later one adds `ROWS` rows.
    fn commit(store: &Store, id: u8) -> Result<Revision, Error> {
        let root = store.root();
        let mut staged = Staged::new(&root);
        if root.revision() == Revision(0) {
            let table = Table {
                id: TableId(1),
                name: "t".into(),
                next_field_id: 2,
                columns: vec![ColumnDef {
                    id: FieldId(1),
                    name: "a".into(),
                    data_type: DataType::BigInt,
                    nullable: false,
                    default: None,
                    missing: None,
                }],
                keys: vec![Key {
                    id: ConstraintId(2),
                    primary: true,
                    fields: vec![FieldId(1)],
                }],
                checks: Vec::new(),
            };
            staged.change(Change::CreateTable {
                table,
                next_row_id: 1,
            })?;
        } else {
            let first = i64::from(id) * 100;
            let mut rows = (first..first + ROWS as i64).map(|n| Ok(vec![Value::BigInt(n)]));
            staged.insert(TableId(1), &mut rows, &mut |_| Ok(()))?;
        }
        store.commit(TransactionId([id; 16]), staged)
    }

    /// Every acknowledged revision is there, the doubtful commit is whole or
    /// absent, and the log ends at the opened revision. Returns what was seen.
    fn check(disk: &Sim, store: &Store, acked: &Acked, case: &str) -> Acked {
        let mut acked = acked.clone();
        for &(id, revision) in &acked {
            let found = store.committed(TransactionId([id; 16]));
            assert_eq!(found, Some(Revision(revision)), "{case}: identity {id}");
        }
        if let Some(revision) = store.committed(TransactionId([DOUBTFUL; 16]))
            && !acked.iter().any(|&(id, _)| id == DOUBTFUL)
        {
            acked.push((DOUBTFUL, revision.0));
        }
        let root = store.root();
        let revision = root.revision().0;
        assert_eq!(revision, acked.len() as u64, "{case}");
        let rows = revision.saturating_sub(1) * ROWS;
        assert_eq!(root.row_count(TableId(1)), rows, "{case}");
        let log = disk.read(Path::new("/db/log-00000001")).unwrap();
        assert_eq!(log.len() as u64, store.writer().log_end, "{case}");
        acked
    }

    /// Opens, commits three times, and reopens after each commit with and
    /// without a power loss.
    fn commits(fs: &Sim, acked: &Acked, case: &str) {
        let disk = fs.crash(None).mounted();
        let store = open(&disk).unwrap_or_else(|e| panic!("{case}: {e}"));
        let mut acked = check(&disk, &store, acked, case);
        for id in 10..13 {
            let revision = commit(&store, id).unwrap_or_else(|e| panic!("{case}: {e}"));
            acked.push((id, revision.0));
            for power in [false, true] {
                let disk = disk.crash(power.then_some(Loss::TOTAL));
                let case = format!("{case}; after commit {id}, power loss {power}");
                let store = open(&disk).unwrap_or_else(|e| panic!("{case}: {e}"));
                check(&disk, &store, &acked, &case);
            }
        }
    }

    #[test]
    fn health_is_of_one_moment() {
        let store = init(&Sim::new()).unwrap();
        let empty = |n: u32| {
            let id = u128::from(n).to_le_bytes();
            let staged = Staged::new(&store.root());
            store.commit(TransactionId(id), staged).unwrap();
        };
        let start = store.status().log_bytes;
        empty(0);
        // Commits without an operation all add the same number of bytes.
        let frame = store.status().log_bytes - start;
        let done = AtomicBool::new(false);
        // Ends the readers when a commit panics too, or the scope would wait for them.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Relaxed);
            }
        }
        std::thread::scope(|scope| {
            let _stop = Stop(&done);
            for _ in 0..256 {
                scope.spawn(|| {
                    while !done.load(Relaxed) {
                        let health = store.status();
                        let end = start + health.revision.0 * frame;
                        assert_eq!(health.log_bytes, end, "{}", health.revision);
                    }
                });
            }
            (1..2_000).for_each(empty);
        });
    }

    /// A disk state, what must be there, and whether init was reported.
    type State3 = (Image, Acked, bool);

    #[derive(Default)]
    struct Seen {
        stopped: Vec<State3>,
        reopened: Vec<State3>,
    }

    fn new_state(seen: &mut Vec<State3>, fs: &Sim, acked: &Acked, made: bool) -> bool {
        let fs = fs.state_key();
        let new = !seen
            .iter()
            .any(|(f, a, m)| *f == fs && a == acked && *m == made);
        if new {
            seen.push((fs, acked.clone(), made));
        }
        new
    }

    /// From what a stopped or failed init or commit left: open, itself stopped
    /// or failed at every file operation, and then three commits.
    fn recovers(left: &Sim, acked: &Acked, made: bool, seen: &mut Seen, case: &str) {
        for power in [false, true] {
            let fs = left.crash(power.then_some(Loss::TOTAL));
            if !new_state(&mut seen.stopped, &fs, acked, made) {
                continue;
            }
            let case = format!("{case}, power loss {power}");
            // Only an init that was never reported may leave no database.
            if let Err(error) = open(&fs.crash(None).mounted()) {
                let unfinished = !made && error.code == ErrorCode::NotADatabase;
                assert!(unfinished, "{case}: {error}");
                continue;
            }
            commits(&fs, acked, &case);
            for mode in FAULTS {
                for after in 0.. {
                    let disk = fs.crash(None);
                    disk.arm(after, mode);
                    let opened = open(&disk);
                    let fired = disk.disarm().fired;
                    let case = format!("{case}; open {mode:?} at {after}");
                    let acked = match &opened {
                        Ok(store) => check(&disk, store, acked, &case),
                        Err(error) => {
                            let found = (error.code, error.revision);
                            assert_eq!(found, (ErrorCode::IoError, None), "{case}: {error}");
                            acked.clone()
                        }
                    };
                    let opened = opened.map(drop);
                    for power in [false, true] {
                        let fs = disk.crash(power.then_some(Loss::TOTAL));
                        if !new_state(&mut seen.reopened, &fs, &acked, made) {
                            continue;
                        }
                        // Still nothing was reported for this init.
                        if !made
                            && opened.is_err()
                            && matches!(open(&fs.crash(None).mounted()),
                                Err(e) if e.code == ErrorCode::NotADatabase)
                        {
                            continue;
                        }
                        commits(&fs, &acked, &format!("{case}, power loss {power}"));
                    }
                    // This open ran to its end, so what it showed has to stay.
                    if !fired {
                        break;
                    }
                }
            }
        }
    }

    /// A third commit whose record was never written, over a slot longer than a record.
    fn long_slot(seen: &mut Seen) {
        let disk = Sim::new();
        let store = init(&disk).unwrap();
        let mut acked = Vec::new();
        for id in [1, 2] {
            acked.push((id, commit(&store, id).unwrap().0));
        }
        let before = disk.crash(None);
        commit(&store, DOUBTFUL).unwrap();
        let slot = FRONTIER[(store.writer().sequence % 2) as usize];
        let slot = Path::new("/db").join(slot);
        let fs = disk.crash(None);
        let mut bytes = before.read(&slot).unwrap();
        bytes.resize(2 * bytes.len() + 1, 0);
        fs.put(&slot, &bytes);
        recovers(&fs, &acked, true, seen, "a long slot");
    }

    #[test]
    fn reopened_store_survives_power_loss() {
        let mut seen = Seen::default();
        long_slot(&mut seen);
        for mode in FAULTS {
            for after in 0.. {
                let disk = Sim::new();
                disk.arm(after, mode);
                let found = init(&disk);
                let report = disk.disarm();
                let (made, fired) = (found.is_ok(), report.fired);
                let case = format!("init {mode:?} at {after}");
                // A failure to write the note is ignored.
                if fired && report.op == "sync" && disk.steps()[after].name != "settled" {
                    let message = found.err().expect("a file sync fails").message;
                    assert!(message.starts_with("cannot sync /db/"), "{case}: {message}");
                }
                recovers(&disk, &Vec::new(), made, &mut seen, &case);
                if !fired {
                    break;
                }
            }
        }
        for mode in FAULTS {
            for after in 0.. {
                let disk = Sim::new();
                let store = init(&disk).unwrap();
                let mut acked = Vec::new();
                for id in [1, 2] {
                    acked.push((id, commit(&store, id).unwrap().0));
                }
                disk.arm(after, mode);
                let doubtful = commit(&store, DOUBTFUL);
                let fault = disk.disarm();
                let case = format!("commit {mode:?} at {after}");
                if fault.wrote {
                    assert!(doubtful.is_err(), "{case}");
                    let next = commit(&store, 4).unwrap_err();
                    assert_eq!(next.code, ErrorCode::ReadOnly, "{case}: {next}");
                }
                match doubtful {
                    Ok(revision) => acked.push((DOUBTFUL, revision.0)),
                    // Nothing of it is visible before an open reads it back.
                    Err(_) => {
                        let root = store.root();
                        let seen = (root.revision(), root.row_count(TableId(1)));
                        assert_eq!(seen, (Revision(2), ROWS), "{case}");
                        let found = store.committed(TransactionId([DOUBTFUL; 16]));
                        assert_eq!(found, None, "{case}");
                    }
                }
                drop(store);
                recovers(&disk, &acked, true, &mut seen, &case);
                if !fault.fired {
                    break;
                }
            }
        }
    }

    /// The files of `from` on an empty disk, as a program that syncs nothing
    /// copies them.
    fn unsynced_copy(from: &Sim) -> Sim {
        let disk = Sim::new();
        let dir = Path::new("/db");
        disk.create_dir(dir).unwrap();
        for (name, bytes) in from.files(dir) {
            let file = disk.create(&dir.join(name)).unwrap();
            file.write_at(&bytes, 0).unwrap();
        }
        disk
    }

    #[test]
    fn copied_store_keeps_commits_after_power_loss() {
        // Checkpoints, a frame beyond the frontier, bytes after the last frame.
        for source_kind in [
            (0, false, false),
            (1, false, false),
            (2, false, false),
            (0, false, true),
            (0, true, true),
        ] {
            let (checkpoints, beyond, tail) = source_kind;
            let source = Sim::new();
            let store = init(&source).unwrap();
            let mut acked = vec![(1, commit(&store, 1).unwrap().0)];
            if checkpoints > 0 {
                store.checkpoint().unwrap();
            }
            if checkpoints > 1 {
                acked.push((2, commit(&store, 2).unwrap().0));
                store.checkpoint().unwrap();
            }
            if beyond {
                // The record of this commit is put back to what it was before.
                let before = source.crash(None);
                acked.push((2, commit(&store, 2).unwrap().0));
                let slot = FRONTIER[(store.writer().sequence % 2) as usize];
                let slot = Path::new("/db").join(slot);
                source.put(&slot, &before.read(&slot).unwrap());
            }
            drop(store);
            if tail {
                let log = Path::new("/db/log-00000001");
                let mut bytes = source.read(log).unwrap();
                bytes.extend([7; 9]);
                source.put(log, &bytes);
            }
            let made = acked.clone();

            let disk = unsynced_copy(&source);
            let before = disk.steps().len();
            let store = open(&disk).unwrap();
            let noticed: Vec<NoticeKind> = store.notices().iter().map(|n| n.kind).collect();
            let cut = &[NoticeKind::TailDiscarded][..usize::from(tail)];
            assert_eq!(noticed, cut, "{source_kind:?}");
            let steps = disk.steps().split_off(before);
            // Before a commit syncs the log and a frontier slot again, and after.
            for committed in [false, true] {
                if committed {
                    acked.push((4, commit(&store, 4).unwrap().0));
                }
                for loss in Loss::all().chain(Loss::further(disk.unsynced_entries())) {
                    let left = disk.crash(Some(loss));
                    let case = format!("{source_kind:?}, commit {committed}, {loss:?}");
                    let found = open(&left).unwrap_or_else(|e| panic!("{case}: {e}"));
                    assert_eq!(found.notices(), [], "{case}");
                    check(&left, &found, &acked, &case);
                }
            }
            drop(store);

            // A write or sync of the open that fails loses nothing that a later
            // open and commit report.
            let mut parents = 0;
            for (at, step) in steps.iter().enumerate() {
                let synced = step.op.starts_with("sync");
                if !synced && step.op != "write" {
                    continue;
                }
                let case = format!("{source_kind:?}, {} at {at}", step.op);
                let disk = unsynced_copy(&source);
                disk.arm(at, Fault::Fail);
                let failed = open(&disk).err();
                disk.disarm();
                if let Some(error) = failed {
                    assert_eq!(error.code, ErrorCode::IoError, "{case}: {error}");
                    assert!(!error.message.contains("copy it"), "{case}: {error}");
                    assert!(error.message.starts_with("cannot "), "{case}: {error}");
                    // The parent of `/db` is the root, which has no file name.
                    if synced && step.name.is_empty() {
                        parents += 1;
                        let named = "cannot sync the directory / that holds the database:";
                        assert!(error.message.starts_with(named), "{case}: {error}");
                    }
                }
                let disk = disk.mounted();
                let found = open(&disk).unwrap_or_else(|e| panic!("{case}: {e}"));
                let mut acked = check(&disk, &found, &made, &case);
                acked.push((4, commit(&found, 4).unwrap().0));
                for loss in Loss::all().chain(Loss::further(disk.unsynced_entries())) {
                    let left = disk.crash(Some(loss));
                    let case = format!("{case}, {loss:?}");
                    let found = open(&left).unwrap_or_else(|e| panic!("{case}: {e}"));
                    check(&left, &found, &acked, &case);
                }
            }
            assert_eq!(parents, 1, "{source_kind:?}");
        }
    }

    fn table(id: u32, columns: u32, data_type: DataType, keys: u32) -> Change {
        let columns: Vec<ColumnDef> = (1..=columns)
            .map(|n| ColumnDef {
                id: FieldId(n),
                name: format!("c{n}"),
                data_type,
                nullable: true,
                default: None,
                missing: None,
            })
            .collect();
        let keys = (1..=keys)
            .map(|n| Key {
                id: ConstraintId(id + n),
                primary: false,
                fields: vec![FieldId(1)],
            })
            .collect();
        let table = Table {
            id: TableId(id),
            name: format!("t{id}"),
            next_field_id: columns.len() as u32 + 1,
            columns,
            keys,
            checks: Vec::new(),
        };
        Change::CreateTable {
            table,
            next_row_id: 1,
        }
    }

    /// Stages `change` and then `rows` of table `into`, and commits both.
    fn write(
        store: &Store,
        change: Option<Change>,
        into: u32,
        rows: &[Vec<Value>],
    ) -> Result<(), Error> {
        let mut staged = Staged::new(&store.root());
        if let Some(change) = change {
            staged.change(change)?;
        }
        if !rows.is_empty() {
            let mut rows = rows.iter().cloned().map(Ok);
            staged.insert(TableId(into), &mut rows, &mut |_| Ok(()))?;
        }
        let id = TransactionId([store.root().revision().0 as u8 + 1; 16]);
        store.commit(id, staged).map(drop)
    }

    fn within(disk: &Sim, max: u64, new: bool) -> Result<Store, Error> {
        let (vfs, path) = (Arc::new(disk.clone()), Path::new("/db"));
        let limits = crate::StoreLimits {
            max_store_bytes: max,
            ..Default::default()
        };
        if new {
            Store::init(vfs, path, limits, ID)
        } else {
            Store::open(vfs, path, limits)
        }
    }

    fn over(result: Result<(), Error>, row: u64) {
        let error = result.unwrap_err();
        assert_eq!(
            (error.code, error.detail("limit"), error.row),
            (ErrorCode::LimitExceeded, Some("MAX_HELD_BYTES"), Some(row)),
            "{error}"
        );
    }

    /// A store above a lowered limit opens, and only what adds to it is refused.
    fn above(disk: &Sim, max: u64) {
        let store = within(disk, max, false).unwrap();
        assert!(store.root().bytes() > max);
        let id = store.root().catalog().next_object_id();
        full(&store, table(id, 1, DataType::BigInt, 0));
    }

    /// A change of the catalog that the limit refuses, which leaves the revision as it was.
    fn full(store: &Store, change: Change) {
        let before = store.root().revision();
        let error = write(store, Some(change), 1, &[]).unwrap_err();
        assert_eq!(
            (error.code, error.detail("limit")),
            (ErrorCode::LimitExceeded, Some("MAX_HELD_BYTES")),
            "{error}"
        );
        assert_eq!(store.root().revision(), before);
    }

    /// A store at `max` holding one table and no rows.
    fn created(max: u64, create: Change) -> (Sim, Store) {
        let disk = Sim::new();
        let store = within(&disk, max, true).unwrap();
        write(&store, Some(create), 1, &[]).unwrap();
        (disk, store)
    }

    /// `rows` fill the limit to the byte: the store opens again at it and not below it.
    fn fills(disk: Sim, store: Store, max: u64, rows: &[Vec<Value>]) {
        write(&store, None, 1, rows).unwrap();
        drop(store);
        assert_eq!(within(&disk, max, false).unwrap().root().bytes(), max);
        above(&disk, max - 1);
    }

    /// Table `id` of one BIGINT column with `checks`, whose IDs follow its own.
    fn checked(id: u32, checks: &[Expr]) -> Change {
        let Change::CreateTable {
            mut table,
            next_row_id,
        } = table(id, 1, DataType::BigInt, 0)
        else {
            unreachable!("built as one");
        };
        table.checks = (id + 1..)
            .zip(checks)
            .map(|(id, expr)| Check {
                id: ConstraintId(id),
                expr: expr.clone(),
            })
            .collect();
        Change::CreateTable { table, next_row_id }
    }

    #[test]
    fn rows_are_charged_by_their_memory() {
        // The catalog charge of `table(1, columns, _, keys)`: the table and its
        // name, each column and its name, each key with its one key column.
        let entry = |columns: u64, keys: u64| {
            let names: u64 = (1..=columns).map(|n| format!("c{n}").len() as u64).sum();
            256 + 2 + 256 * columns + names + 2 * 256 * keys
        };
        let block = |columns: u64| 320 + 16 * columns;

        // A NULL is 1 byte stored and 32 held.
        let mut padded = vec![Value::Null; 1024];
        padded[0] = Value::BigInt(1);
        let rows = vec![padded; 4];
        let max = entry(1024, 0) + block(1024) + 3 * 1024 * 32;
        let (disk, store) = created(max, table(1, 1024, DataType::BigInt, 0));
        over(write(&store, None, 1, &rows), 4);
        let root = store.root();
        assert_eq!((root.revision().0, root.row_count(TableId(1))), (1, 0));
        write(&store, None, 1, &rows[..3]).unwrap();
        drop(store);
        let store = within(&disk, max, false).unwrap();
        assert_eq!(store.root().bytes(), max);
        over(write(&store, None, 1, &rows[..1]), 1);
        drop(store);
        above(&disk, max - 1);

        // 64 keys over one TEXT column: each entry holds its own copy.
        let text = |n: u32| vec![Value::Text(format!("{n:0>100}"))];
        let null = vec![Value::Null];
        let value = 32 + 32 + 100;
        let max = entry(1, 64) + block(1) + 2 * (value + 64 * (64 + value)) + 32;
        let (disk, store) = created(max, table(1, 1, DataType::Text, 64));
        over(write(&store, None, 1, &[text(1), text(2), text(3)]), 3);
        let four = [text(1), null.clone(), text(2), null.clone()];
        over(write(&store, None, 1, &four), 4);
        fills(disk, store, max, &four[..3]);

        // Both columns of a key are in its entry.
        let Change::CreateTable { table: mut two, .. } = table(1, 2, DataType::Text, 1) else {
            unreachable!("built as one");
        };
        two.keys[0].fields.push(FieldId(2));
        let create = Change::CreateTable {
            table: two,
            next_row_id: 1,
        };
        let values = (64 + 2) + (64 + 3);
        let max = entry(2, 1) + 256 + block(2) + values + 64 + values;
        let (disk, store) = created(max, create);
        let row = vec![Value::Text("ab".into()), Value::Text("cde".into())];
        fills(disk, store, max, &[row]);

        // A short TEXT has an allocation of its own, and an empty one does not.
        let short = |text: &str| vec![Value::Text(text.into())];
        let five = ["a", "a", "a", "", "a"].map(short);
        let max = entry(1, 0) + block(1) + 3 * 65 + 32;
        let (disk, store) = created(max, table(1, 1, DataType::Text, 0));
        over(write(&store, None, 1, &five), 5);
        fills(disk, store, max, &five[..4]);

        // BYTES count as TEXT does.
        let bytes = |length| vec![Value::Bytes(vec![7; length])];
        let max = entry(1, 0) + block(1) + (64 + 100) + 32;
        let (disk, store) = created(max, table(1, 1, DataType::Bytes, 0));
        over(write(&store, None, 1, &[bytes(100), bytes(0), bytes(0)]), 3);
        fills(disk, store, max, &[bytes(100), bytes(0)]);

        // Each INSERT has a block, whose vectors have no spare capacity.
        let one = [vec![Value::BigInt(1)]];
        let max = entry(1, 0) + 3 * (block(1) + 32);
        let (disk, store) = created(max, table(1, 1, DataType::BigInt, 0));
        let mut staged = Staged::new(&store.root());
        let mut insert = || {
            let mut rows = one.iter().cloned().map(Ok);
            staged.insert(TableId(1), &mut rows, &mut |_| Ok(()))
        };
        for _ in 0..3 {
            insert().unwrap();
        }
        over(insert().map(drop), 1);
        let exact = |root: &crate::Root| {
            let blocks = root.blocks(TableId(1));
            assert_eq!(blocks.len(), 3);
            assert!(blocks.iter().all(|b| b.values.capacity() == 1));
        };
        exact(staged.root());
        store.commit(TransactionId([9; 16]), staged).unwrap();
        drop(store);
        // An open fills the blocks, so two of the three are no longer held.
        let store = within(&disk, max, false).unwrap();
        assert_eq!(store.root().bytes(), max - 2 * block(1));
        let blocks = store.root().blocks(TableId(1));
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].len(), blocks[0].values.capacity()), (3, 3));

        // Each row fits its frame: only the sum over the log passes the limit.
        let row = |n| vec![Value::BigInt(n), Value::BigInt(n)];
        let max = entry(2, 0) + 2 * (block(2) + 64);
        let (disk, store) = created(max, table(1, 2, DataType::BigInt, 0));
        write(&store, None, 1, &[row(1)]).unwrap();
        write(&store, None, 1, &[row(2)]).unwrap();
        assert_eq!(store.root().bytes(), max);
        drop(store);
        let store = within(&disk, max, false).unwrap();
        assert_eq!(store.root().bytes(), max - block(2));
        over(write(&store, None, 1, &[row(3)]), 1);

        // Dropping a column frees its entry and nothing of the rows, which keep its values.
        let max = entry(2, 0) + block(2) + 2 * 64;
        let (disk, store) = created(max, table(1, 2, DataType::BigInt, 0));
        write(&store, None, 1, &[row(1), row(2)]).unwrap();
        let drop_column = Change::DropColumn(TableId(1), FieldId(2));
        write(&store, Some(drop_column), 1, &[]).unwrap();
        assert_eq!(store.root().bytes(), max - (256 + 2));
        over(write(&store, None, 1, &[vec![Value::BigInt(3)]]), 1);
        drop(store);
        let store = within(&disk, max, false).unwrap();
        over(write(&store, None, 1, &[vec![Value::BigInt(3)]]), 1);
        write(&store, Some(Change::DropTable(TableId(1))), 1, &[]).unwrap();
        assert_eq!(store.root().bytes(), 0);
        let create = table(2, 2, DataType::BigInt, 0);
        write(&store, Some(create), 2, &[row(1), row(2)]).unwrap();
        assert_eq!(store.root().bytes(), max);

        // The same without an open in between.
        let (_, store) = created(max, table(1, 2, DataType::BigInt, 0));
        write(&store, None, 1, &[row(1), row(2)]).unwrap();
        write(&store, Some(Change::DropTable(TableId(1))), 1, &[]).unwrap();
        let create = table(2, 2, DataType::BigInt, 0);
        write(&store, Some(create), 2, &[row(1), row(2)]).unwrap();

        // Refused at the row, although the same frame drops the rows again.
        let (disk, store) = created(max, table(1, 2, DataType::BigInt, 0));
        let mut staged = Staged::new(&store.root());
        let mut rows = [row(1), row(2)].into_iter().map(Ok);
        staged
            .insert(TableId(1), &mut rows, &mut |_| Ok(()))
            .unwrap();
        staged.change(Change::DropTable(TableId(1))).unwrap();
        store.commit(TransactionId([9; 16]), staged).unwrap();
        drop(store);
        // Only the net changes are stored, so no open holds the rows.
        assert_eq!(within(&disk, max - 1, false).unwrap().root().bytes(), 0);

        // Without a row: CHECKs of the largest number of nodes.
        let leaf = Expr::new(DataType::BigInt, ExprKind::Literal(Value::BigInt(1)));
        let items = vec![leaf.clone(); boundsdb_types::limits::MAX_EXPR_NODES - 2];
        let largest = Expr::new(DataType::Boolean, ExprKind::In(Box::new(leaf), items));
        let two = [largest.clone(), largest];
        let one_table = entry(1, 0) + 2 * (256 + 128 * 4096);
        let max = 2 * one_table;
        let (disk, store) = created(max, checked(1, &two));
        write(&store, Some(checked(4, &two)), 4, &[]).unwrap();
        full(&store, checked(7, &two));
        drop(store);
        assert_eq!(within(&disk, max, false).unwrap().root().bytes(), max);
        above(&disk, max - 1);

        // A literal of a CHECK counts its length.
        let literal = |length| {
            let value = Value::Bytes(vec![0; length]);
            Box::new(Expr::new(DataType::Bytes, ExprKind::Literal(value)))
        };
        let equal = ExprKind::Binary(BinaryOp::Equal, literal(100_000), literal(0));
        let large = [Expr::new(DataType::Boolean, equal)];
        let max = entry(1, 0) + 256 + 3 * 128 + 100_000;
        let (_, store) = created(max, checked(1, &large));
        assert_eq!(store.root().bytes(), max);
        let disk = Sim::new();
        full(&within(&disk, max - 1, true).unwrap(), checked(1, &large));

        // A rename is charged by the difference of the names.
        let max = entry(1, 0);
        let (disk, store) = created(max, table(1, 1, DataType::BigInt, 0));
        let table_to = |name: &str| Change::RenameTable(TableId(1), name.into());
        let column_to = |name: &str| Change::RenameColumn(TableId(1), FieldId(1), name.into());
        write(&store, Some(table_to("u1")), 1, &[]).unwrap();
        full(&store, table_to("u12"));
        write(&store, Some(column_to("d1")), 1, &[]).unwrap();
        full(&store, column_to("d12"));
        drop(store);
        let store = within(&disk, max, false).unwrap();
        assert_eq!(store.root().bytes(), max);

        // Above a limit, what does not raise the charge is still accepted.
        let mut above = (*store.root()).clone();
        above.max_bytes = Some(0);
        let mut staged = Staged::new(&above);
        for change in [
            table_to("v1"),
            table_to("v"),
            column_to("e"),
            Change::DropTable(TableId(1)),
        ] {
            staged.change(change).unwrap();
        }
        assert_eq!(staged.root().bytes(), 0);
    }

    /// The charge of a whole root, computed from the text of A4 alone.
    fn model(root: &crate::Root) -> u64 {
        fn value(value: &Value) -> u64 {
            match value {
                Value::Text(text) if !text.is_empty() => 32 + 32 + text.len() as u64,
                Value::Bytes(bytes) if !bytes.is_empty() => 32 + 32 + bytes.len() as u64,
                _ => 32,
            }
        }
        fn expr(node: &Expr) -> u64 {
            let (literal, below): (usize, Vec<&Expr>) = match &node.kind {
                ExprKind::Literal(Value::Text(text)) => (text.len(), vec![]),
                ExprKind::Literal(Value::Bytes(bytes)) => (bytes.len(), vec![]),
                ExprKind::Literal(_) | ExprKind::Field(_) | ExprKind::Parameter(_) => (0, vec![]),
                ExprKind::Unary(_, a) | ExprKind::Cast(a) => (0, vec![a]),
                ExprKind::IsNull { operand, .. } => (0, vec![operand]),
                ExprKind::Binary(_, a, b) | ExprKind::NullIf(a, b) => (0, vec![a, b]),
                ExprKind::Case { arms, otherwise } => {
                    let arms = arms.iter().flat_map(|(when, then)| [when, then]);
                    (0, arms.chain(otherwise.as_deref()).collect())
                }
                ExprKind::Coalesce(items) => (0, items.iter().collect()),
                ExprKind::In(a, items) => (0, items.iter().chain([&**a]).collect()),
                ExprKind::Between {
                    operand, low, high, ..
                } => (0, vec![operand, low, high]),
            };
            128 + literal as u64 + below.into_iter().map(expr).sum::<u64>()
        }
        let mut total = 0;
        for table in root.catalog().tables() {
            total += 256 + table.name.len() as u64;
            for column in &table.columns {
                total += 256 + column.name.len() as u64;
            }
            for key in &table.keys {
                total += 256 + 256 * key.fields.len() as u64;
            }
            for check in &table.checks {
                total += 256 + expr(&check.expr);
            }
            for block in root.blocks(table.id) {
                total += 320 + 16 * block.fields.len() as u64;
                for row in block.values.chunks(block.fields.len()) {
                    total += row.iter().map(value).sum::<u64>();
                    for key in &table.keys {
                        let at = |f| block.fields.iter().position(|g| g == f).unwrap();
                        let parts: Vec<&Value> = key.fields.iter().map(|f| &row[at(f)]).collect();
                        if !parts.contains(&&Value::Null) {
                            total += 64 + parts.into_iter().map(value).sum::<u64>();
                        }
                    }
                }
            }
        }
        total
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        /// Empty, short or long, and unique but for one in eight.
        fn text(&mut self, unique: &mut u32) -> String {
            *unique += 1;
            match self.below(8) {
                0 => String::new(),
                1 => "x".repeat(200 + *unique as usize % 200),
                _ => format!("v{unique}"),
            }
        }

        fn value(&mut self, data_type: DataType, unique: &mut u32) -> Value {
            match data_type {
                DataType::Text => Value::Text(self.text(unique)),
                DataType::Bytes => Value::Bytes(self.text(unique).into_bytes()),
                _ => {
                    *unique += 1;
                    let repeated = self.below(8) == 0;
                    Value::BigInt(if repeated { 1 } else { (*unique).into() })
                }
            }
        }

        fn check(&mut self, columns: &[ColumnDef], depth: usize) -> Expr {
            let boolean = |kind| Expr::new(DataType::Boolean, kind);
            let mut unique = 0;
            let data_type = [DataType::Text, DataType::Bytes][self.below(2)];
            let value = self.value(data_type, &mut unique);
            let leaf = Expr::new(data_type, ExprKind::Literal(value));
            let field = &columns[self.below(columns.len())];
            let field = Expr::new(field.data_type, ExprKind::Field(field.id));
            let one = || Box::new(leaf.clone());
            match self.below(if depth == 0 { 2 } else { 9 }) {
                0 => boolean(ExprKind::Binary(BinaryOp::Equal, one(), one())),
                1 => boolean(ExprKind::IsNull {
                    negated: false,
                    operand: Box::new(field),
                }),
                2 => boolean(ExprKind::Unary(
                    UnaryOp::Not,
                    Box::new(self.check(columns, depth - 1)),
                )),
                3 => {
                    let arm = (self.check(columns, depth - 1), self.check(columns, 0));
                    boolean(ExprKind::Case {
                        arms: vec![arm; 1 + self.below(3)],
                        otherwise: (self.below(2) == 0).then(|| Box::new(self.check(columns, 0))),
                    })
                }
                4 => boolean(ExprKind::In(one(), vec![leaf.clone(); 1 + self.below(3)])),
                5 => boolean(ExprKind::Between {
                    negated: true,
                    operand: one(),
                    low: one(),
                    high: one(),
                }),
                6 => boolean(ExprKind::Cast(Box::new(self.check(columns, depth - 1)))),
                7 => boolean(ExprKind::Coalesce(vec![self.check(columns, depth - 1); 2])),
                _ => boolean(ExprKind::NullIf(
                    Box::new(self.check(columns, depth - 1)),
                    Box::new(boolean(ExprKind::IsNull {
                        negated: false,
                        operand: one(),
                    })),
                )),
            }
        }

        fn create(&mut self, next_object_id: u32, name: String) -> Change {
            let types = [DataType::BigInt, DataType::Text, DataType::Bytes];
            let columns: Vec<ColumnDef> = (1..=1 + self.below(4) as u32)
                .map(|n| ColumnDef {
                    id: FieldId(n),
                    name: format!("c{n}"),
                    data_type: types[self.below(3)],
                    nullable: self.below(3) != 0,
                    default: None,
                    missing: None,
                })
                .collect();
            let mut id = next_object_id;
            let mut next = || {
                id += 1;
                ConstraintId(id)
            };
            let keys = (0..self.below(3))
                .map(|_| {
                    let start = self.below(columns.len());
                    let width = 1 + self.below(columns.len());
                    let fields = columns.iter().cycle().skip(start).take(width);
                    Key {
                        id: next(),
                        primary: false,
                        fields: fields.map(|c| c.id).collect(),
                    }
                })
                .collect();
            let checks = (0..self.below(3))
                .map(|_| Check {
                    id: next(),
                    expr: self.check(&columns, 2),
                })
                .collect();
            let table = Table {
                id: TableId(next_object_id),
                name,
                next_field_id: columns.len() as u32 + 1,
                columns,
                keys,
                checks,
            };
            Change::CreateTable {
                table,
                next_row_id: 1,
            }
        }
    }

    /// Every part of the charge of A4, over generated histories.
    #[test]
    fn kept_charge_matches_the_model() {
        let agrees = |root: &crate::Root, max: u64, case: &str| {
            assert_eq!(root.bytes(), model(root), "{case}");
            assert!(root.bytes() <= max, "{case}");
        };
        // What the histories did, so that a change of the generator cannot empty them.
        let mut done = BTreeMap::<&str, u32>::new();
        for seed in 1..=200u64 {
            let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            // Every other history runs into the limit.
            let max = if seed % 2 == 0 {
                9_000
            } else {
                limits::MAX_HELD_BYTES
            };
            let disk = Sim::new();
            let mut store = within(&disk, max, true).unwrap();
            let mut staged = Staged::new(&store.root());
            let mut unique = 0;
            for step in 0..60u8 {
                let case = format!("seed {seed}, step {step}");
                let catalog = staged.root().catalog();
                let tables: Vec<_> = catalog.tables().cloned().collect();
                let table = (!tables.is_empty()).then(|| &*tables[random.below(tables.len())]);
                let name = format!("n{}{}", "y".repeat(random.below(9)), step);
                let taken = random.below(6) == 0;
                let (what, result) = match (random.below(12), table) {
                    (0 | 1, _) | (_, None) if tables.len() < 4 => {
                        let change = random.create(catalog.next_object_id(), name);
                        ("create", staged.change(change))
                    }
                    (2, Some(table)) => {
                        let name = if taken { table.name.clone() } else { name };
                        let change = Change::RenameTable(table.id, name);
                        ("rename table", staged.change(change))
                    }
                    (3, Some(table)) => {
                        let column = &table.columns[random.below(table.columns.len())];
                        let name = if taken { column.name.clone() } else { name };
                        let change = Change::RenameColumn(table.id, column.id, name);
                        ("rename column", staged.change(change))
                    }
                    (4, Some(table)) => {
                        let column = &table.columns[random.below(table.columns.len())];
                        let change = Change::DropColumn(table.id, column.id);
                        ("drop column", staged.change(change))
                    }
                    (5, Some(table)) => ("drop table", staged.change(Change::DropTable(table.id))),
                    (6..=9, Some(table)) => {
                        let rows: Vec<Vec<Value>> = (0..1 + random.below(3))
                            .map(|_| {
                                let columns = table.columns.iter();
                                columns
                                    .map(|c| {
                                        if random.below(if c.nullable { 4 } else { 40 }) == 0 {
                                            Value::Null
                                        } else {
                                            random.value(c.data_type, &mut unique)
                                        }
                                    })
                                    .collect()
                            })
                            .collect();
                        let mut rows = rows.into_iter().map(Ok);
                        let count = staged.insert(table.id, &mut rows, &mut |_| Ok(()));
                        ("insert", count.map(drop))
                    }
                    (kind, _) => {
                        let before = std::mem::replace(&mut staged, Staged::new(&store.root()));
                        let id = TransactionId([step + 1; 16]);
                        store.commit(id, before).unwrap();
                        agrees(&store.root(), max, &case);
                        if kind == 11 {
                            drop(store);
                            store =
                                within(&disk, max, false).unwrap_or_else(|e| panic!("{case}: {e}"));
                            agrees(&store.root(), max, &case);
                        }
                        staged = Staged::new(&store.root());
                        (if kind == 11 { "reopen" } else { "commit" }, Ok(()))
                    }
                };
                match result {
                    Ok(()) => *done.entry(what).or_default() += 1,
                    Err(e) if e.detail("limit") == Some("MAX_HELD_BYTES") => {
                        *done.entry("over").or_default() += 1;
                    }
                    Err(e) => {
                        assert_ne!(e.message, "a CHECK is ill-typed", "{case}");
                        *done.entry("refused").or_default() += 1;
                    }
                }
                agrees(staged.root(), max, &case);
            }
        }
        assert_eq!(done.len(), 10, "{done:?}");
        assert!(done.values().all(|&n| n > 50), "{done:?}");

        // One statement that fills more than one row block.
        let disk = Sim::new();
        let store = within(&disk, limits::MAX_HELD_BYTES, true).unwrap();
        let create = table(1, 1, DataType::BigInt, 0);
        let rows = vec![vec![Value::Null]; boundsdb_wal::MAX_BATCH + 1];
        write(&store, Some(create), 1, &rows).unwrap();
        assert_eq!(store.root().blocks(TableId(1)).len(), 2);
        agrees(&store.root(), limits::MAX_HELD_BYTES, "two blocks");
        drop(store);
        let store = within(&disk, limits::MAX_HELD_BYTES, false).unwrap();
        agrees(
            &store.root(),
            limits::MAX_HELD_BYTES,
            "two blocks, reopened",
        );
    }
}
