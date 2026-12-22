//! The commit steps. Nothing is reported before the log and then the frontier
//! are durable.

use std::io;
use std::sync::{Arc, MutexGuard, PoisonError};

use boundsdb_types::{Digest, Error, ErrorCode, Revision, TransactionId, limit_exceeded};
use boundsdb_wal::{Frame, Frontier};

use crate::open::{FRONTIER, LOG};
use crate::replay::Identities;
use crate::{Staged, Store};

/// What the next commit builds on. Guarded by the writer mutex.
pub(crate) struct Writer {
    pub log_end: u64,
    /// The end of the log at the newest checkpoint.
    pub checkpoint_end: u64,
    /// The sequence of the newest frontier record.
    pub sequence: u64,
    /// The digest that the next frame follows.
    pub digest: Digest,
    pub identities: Identities,
    /// Set after a failed or uncertain write, until the store is opened again.
    pub read_only: bool,
}

const RETRY: &str = "reopen, look up the identity, and retry only what is not committed";

fn io_failed(step: &str, error: io::Error) -> Error {
    let message = format!("cannot {step}: {error}; {RETRY}");
    Error::new(ErrorCode::IoError, message)
}

fn uncertain(step: &str, error: io::Error) -> Error {
    let message = format!("cannot {step}: {error}; the commit may or may not be durable");
    Error::new(ErrorCode::CommitUnknown, message)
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
            let message = "writes stopped after an earlier failed commit";
            return Err(Error::new(ErrorCode::ReadOnly, message));
        }
        if let Some(&revision) = writer.identities.get(&id) {
            let message = format!("the identity {id} is committed at revision {revision}");
            let mut error = Error::new(ErrorCode::DuplicateTransaction, message);
            error.revision = Some(revision);
            return Err(error);
        }
        let current = self.root();
        if staged.base() != current.revision() {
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
        let (mut root, ops) = staged.into_parts();
        root.revision = Revision(current.revision().0 + 1);
        let frame = Frame {
            transaction: id,
            revision: root.revision,
            catalog_version: root.catalog().version(),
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
            revision: root.revision,
            log_end: end,
            frame_digest: digest,
        };

        // Both files are opened before the first write, so a failure here is harmless.
        let log = self.vfs.open(&self.dir.join(LOG));
        let log = log.map_err(|e| io_failed("open the log", e))?;
        let slot = FRONTIER[(sequence % 2) as usize];
        let slot = self.vfs.open(&self.dir.join(slot));
        let slot = slot.map_err(|e| io_failed("open the frontier", e))?;
        let length = log.length().map_err(|e| io_failed("read the log", e))?;
        if length < writer.log_end {
            writer.read_only = true;
            let message = "the log is shorter than its committed end";
            return Err(Error::new(ErrorCode::Corrupt, message).with("file", LOG));
        }

        // Any failure from here stops writes until the next open.
        writer.read_only = true;
        log.write_at(&bytes, writer.log_end)
            .map_err(|e| io_failed("append to the log", e))?;
        log.sync().map_err(|e| uncertain("sync the log", e))?;
        slot.write_at(&record.encode(), 0)
            .map_err(|e| uncertain("write the frontier", e))?;
        slot.sync().map_err(|e| uncertain("sync the frontier", e))?;

        let revision = root.revision;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(root);
        writer.identities.insert(id, revision);
        writer.log_end = end;
        writer.digest = digest;
        writer.sequence = sequence;
        writer.read_only = false;
        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs::TryLockError;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use boundsdb_catalog::{Change, Check, ColumnDef, Key, Table};
    use boundsdb_types::{
        BinaryOp, ConstraintId, DataType, DatabaseId, Expr, ExprKind, FieldId, TableId, UnaryOp,
        Value,
    };

    use boundsdb_types::limits;

    use super::*;
    use crate::{Vfs, VfsFile};

    #[derive(Clone, Default, PartialEq)]
    struct Inode {
        directory: bool,
        /// What a read returns.
        live: Vec<u8>,
        /// What survives a power loss.
        durable: Vec<u8>,
        /// Writes since the last sync, failed or not; `None` cuts at the offset.
        unsynced: Vec<(usize, Option<Vec<u8>>)>,
    }

    type Names = BTreeMap<PathBuf, usize>;

    /// A file system that keeps only synced bytes and synced names through a
    /// power loss. A failed sync loses what it covered for good.
    #[derive(Clone, Default, PartialEq)]
    struct Fs {
        inodes: Vec<Inode>,
        names: Names,
        saved: Names,
        /// Each entry is applied whole, as a rename is.
        unsynced: Vec<Vec<(PathBuf, Option<usize>)>>,
    }

    fn change(bytes: &mut Vec<u8>, offset: usize, data: Option<&[u8]>) {
        let Some(data) = data else {
            return bytes.resize(offset, 0);
        };
        bytes.resize(bytes.len().max(offset + data.len()), 0);
        bytes[offset..offset + data.len()].copy_from_slice(data);
    }

    impl Fs {
        fn power_loss(&mut self) {
            for inode in &mut self.inodes {
                inode.live = inode.durable.clone();
                inode.unsynced.clear();
            }
            self.names = self.saved.clone();
            self.unsynced.clear();
        }

        fn write(&mut self, inode: usize, offset: usize, data: Option<&[u8]>) {
            let inode = &mut self.inodes[inode];
            change(&mut inode.live, offset, data);
            inode.unsynced.push((offset, data.map(<[u8]>::to_vec)));
        }

        fn sync(&mut self, inode: usize, saved: bool) {
            let inode = &mut self.inodes[inode];
            for (offset, data) in std::mem::take(&mut inode.unsynced) {
                if saved {
                    change(&mut inode.durable, offset, data.as_deref());
                }
            }
        }

        fn sync_dir(&mut self, dir: &Path, saved: bool) {
            let (here, other): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unsynced)
                .into_iter()
                .partition(|names| names[0].0.parent() == Some(dir));
            self.unsynced = other;
            for (name, inode) in here.into_iter().flatten().filter(|_| saved) {
                match inode {
                    Some(inode) => self.saved.insert(name, inode),
                    None => self.saved.remove(&name),
                };
            }
        }

        fn rename_names(&mut self, names: Vec<(PathBuf, Option<usize>)>) {
            for (name, inode) in &names {
                match inode {
                    Some(inode) => self.names.insert(name.clone(), *inode),
                    None => self.names.remove(name),
                };
            }
            self.unsynced.push(names);
        }

        fn find(&self, path: &Path) -> io::Result<usize> {
            let found = self.names.get(path).copied();
            found.ok_or_else(|| ErrorKind::NotFound.into())
        }

        fn add(&mut self, path: &Path, directory: bool) -> io::Result<usize> {
            if self.names.contains_key(path) {
                return Err(ErrorKind::AlreadyExists.into());
            }
            self.inodes.push(Inode {
                directory,
                ..Inode::default()
            });
            let inode = self.inodes.len() - 1;
            self.rename_names(vec![(path.to_owned(), Some(inode))]);
            Ok(inode)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Mode {
        /// The process dies before the operation.
        Stop,
        /// The process dies after half of a write.
        Torn,
        /// The operation fails and the process goes on: a write is short and
        /// a sync loses what it covered.
        Fail,
    }

    const MODES: [Mode; 3] = [Mode::Stop, Mode::Torn, Mode::Fail];

    #[derive(Default)]
    struct Fault {
        /// The operations still to run, and then how one fails.
        armed: Option<(usize, Mode)>,
        dead: bool,
        fired: bool,
        /// Whether the failed operation was a write, a cut or a sync of a file.
        wrote: bool,
    }

    #[derive(Default)]
    struct State {
        fs: Mutex<Fs>,
        fault: Mutex<Fault>,
    }

    impl State {
        fn hit(&self, writes: bool) -> Option<Mode> {
            let mut fault = self.fault.lock().unwrap();
            if fault.dead {
                return Some(Mode::Stop);
            }
            let (left, mode) = fault.armed?;
            if left > 0 {
                fault.armed = Some((left - 1, mode));
                return None;
            }
            fault.armed = None;
            fault.fired = true;
            fault.wrote = writes;
            fault.dead = mode != Mode::Fail;
            Some(mode)
        }

        fn run(&self) -> io::Result<std::sync::MutexGuard<'_, Fs>> {
            match self.hit(false) {
                None => Ok(self.fs.lock().unwrap()),
                Some(_) => Err(io::Error::other("injected")),
            }
        }
    }

    #[derive(Clone, Default)]
    struct Disk(Arc<State>);

    impl Disk {
        fn new(fs: Fs) -> Disk {
            let disk = Disk::default();
            *disk.0.fs.lock().unwrap() = fs;
            disk
        }

        fn fs(&self) -> Fs {
            self.0.fs.lock().unwrap().clone()
        }

        fn arm(&self, after: usize, mode: Mode) {
            self.0.fault.lock().unwrap().armed = Some((after, mode));
        }

        /// Ends the faults and returns what they did.
        fn disarm(&self) -> Fault {
            std::mem::take(&mut *self.0.fault.lock().unwrap())
        }

        fn init(&self) -> Result<Store, Error> {
            let vfs = Arc::new(self.clone());
            Store::init(vfs, Path::new("/db"), Default::default(), ID)
        }

        fn open(&self) -> Result<Store, Error> {
            Store::open(Arc::new(self.clone()), Path::new("/db"), Default::default())
        }
    }

    struct Handle(Arc<State>, usize);

    impl Vfs for Disk {
        fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
            let fs = self.0.run()?;
            if path != Path::new("/") {
                fs.find(path)?;
            }
            Ok(path.to_owned())
        }
        fn create_dir(&self, path: &Path) -> io::Result<()> {
            self.0.run()?.add(path, true).map(drop)
        }
        fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            let inode = self.0.run()?.add(path, false)?;
            Ok(Box::new(Handle(self.0.clone(), inode)))
        }
        fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            self.create(path)
        }
        fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            let fs = self.0.run()?;
            let inode = fs.find(path)?;
            if fs.inodes[inode].directory {
                return Err(ErrorKind::InvalidData.into());
            }
            Ok(Box::new(Handle(self.0.clone(), inode)))
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut fs = self.0.run()?;
            let inode = fs.find(from)?;
            fs.rename_names(vec![(from.to_owned(), None), (to.to_owned(), Some(inode))]);
            Ok(())
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            let mut fs = self.0.run()?;
            fs.find(path)?;
            fs.rename_names(vec![(path.to_owned(), None)]);
            Ok(())
        }
        fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
            let fs = self.0.run()?;
            fs.find(path)?;
            let inside = fs.names.keys().filter(|name| name.parent() == Some(path));
            Ok(inside
                .filter_map(|name| name.file_name())
                .map(OsString::from)
                .collect())
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            let hit = self.0.hit(false);
            if hit.is_none() || hit == Some(Mode::Fail) {
                self.0.fs.lock().unwrap().sync_dir(path, hit.is_none());
            }
            hit.map_or(Ok(()), |_| Err(io::Error::other("injected")))
        }
    }

    impl VfsFile for Handle {
        fn try_lock(&self) -> Result<(), TryLockError> {
            Ok(())
        }
        fn is_at(&self, path: &Path) -> io::Result<bool> {
            Ok(self.0.run()?.names.get(path) == Some(&self.1))
        }
        fn length(&self) -> io::Result<u64> {
            Ok(self.0.run()?.inodes[self.1].live.len() as u64)
        }
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
            let fs = self.0.run()?;
            let end = offset as usize + buffer.len();
            let found = fs.inodes[self.1].live.get(offset as usize..end);
            buffer.copy_from_slice(found.ok_or(ErrorKind::UnexpectedEof)?);
            Ok(())
        }
        fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
            let hit = self.0.hit(true);
            let kept = match hit {
                None => data.len(),
                Some(Mode::Stop) => 0,
                Some(_) => data.len() / 2,
            };
            if kept > 0 {
                let mut fs = self.0.fs.lock().unwrap();
                fs.write(self.1, offset as usize, Some(&data[..kept]));
            }
            hit.map_or(Ok(()), |_| Err(io::Error::other("injected")))
        }
        fn sync(&self) -> io::Result<()> {
            let hit = self.0.hit(true);
            if hit.is_none() || hit == Some(Mode::Fail) {
                self.0.fs.lock().unwrap().sync(self.1, hit.is_none());
            }
            hit.map_or(Ok(()), |_| Err(io::Error::other("injected")))
        }
        fn truncate(&self, length: u64) -> io::Result<()> {
            if self.0.hit(true).is_some() {
                return Err(io::Error::other("injected"));
            }
            let mut fs = self.0.fs.lock().unwrap();
            fs.write(self.1, length as usize, None);
            Ok(())
        }
        fn keep_owner_and_mode(&self, path: &Path) -> io::Result<()> {
            self.0.run()?.find(path).map(drop)
        }
    }

    const ID: DatabaseId = DatabaseId([1; 16]);
    const ROWS: u64 = 20;
    /// The identity of the commit that is stopped or failed.
    const DOUBTFUL: u8 = 3;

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
    fn check(disk: &Disk, store: &Store, acked: &Acked, case: &str) -> Acked {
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
        let fs = disk.fs();
        let log = &fs.inodes[fs.names[Path::new("/db/log-00000001")]];
        assert_eq!(log.live.len() as u64, store.writer().log_end, "{case}");
        acked
    }

    /// Opens, commits three times, and reopens after each commit with and
    /// without a power loss.
    fn commits(fs: &Fs, acked: &Acked, case: &str) {
        let disk = Disk::new(fs.clone());
        let store = disk.open().unwrap_or_else(|e| panic!("{case}: {e}"));
        let mut acked = check(&disk, &store, acked, case);
        for id in 10..13 {
            let revision = commit(&store, id).unwrap_or_else(|e| panic!("{case}: {e}"));
            acked.push((id, revision.0));
            for power in [false, true] {
                let mut fs = disk.fs();
                if power {
                    fs.power_loss();
                }
                let disk = Disk::new(fs);
                let case = format!("{case}; after commit {id}, power loss {power}");
                let store = disk.open().unwrap_or_else(|e| panic!("{case}: {e}"));
                check(&disk, &store, &acked, &case);
            }
        }
    }

    /// A disk state, what must be there, and whether init was reported.
    type State3 = (Fs, Acked, bool);

    #[derive(Default)]
    struct Seen {
        stopped: Vec<State3>,
        reopened: Vec<State3>,
    }

    fn new_state(seen: &mut Vec<State3>, fs: &Fs, acked: &Acked, made: bool) -> bool {
        let new = !seen
            .iter()
            .any(|(f, a, m)| f == fs && a == acked && *m == made);
        if new {
            seen.push((fs.clone(), acked.clone(), made));
        }
        new
    }

    /// From what a stopped or failed init or commit left: open, itself stopped
    /// or failed at every file operation, and then three commits.
    fn recovers(left: &Fs, acked: &Acked, made: bool, seen: &mut Seen, case: &str) {
        for power in [false, true] {
            let mut fs = left.clone();
            if power {
                fs.power_loss();
            }
            if !new_state(&mut seen.stopped, &fs, acked, made) {
                continue;
            }
            let case = format!("{case}, power loss {power}");
            // Only an init that was never reported may leave no database.
            if let Err(error) = Disk::new(fs.clone()).open() {
                let unfinished = !made && error.code == ErrorCode::NotADatabase;
                assert!(unfinished, "{case}: {error}");
                continue;
            }
            commits(&fs, acked, &case);
            for mode in MODES {
                for after in 0.. {
                    let disk = Disk::new(fs.clone());
                    disk.arm(after, mode);
                    let opened = disk.open();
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
                        let mut fs = disk.fs();
                        if power {
                            fs.power_loss();
                        }
                        if !new_state(&mut seen.reopened, &fs, &acked, made) {
                            continue;
                        }
                        // Still nothing was reported for this init.
                        if !made
                            && opened.is_err()
                            && matches!(Disk::new(fs.clone()).open(),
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
        let disk = Disk::default();
        let store = disk.init().unwrap();
        let mut acked = Vec::new();
        for id in [1, 2] {
            acked.push((id, commit(&store, id).unwrap().0));
        }
        let before = disk.fs();
        commit(&store, DOUBTFUL).unwrap();
        let slot = FRONTIER[(store.writer().sequence % 2) as usize];
        let slot = before.names[&Path::new("/db").join(slot)];
        let mut fs = disk.fs();
        let mut bytes = before.inodes[slot].live.clone();
        bytes.resize(2 * bytes.len() + 1, 0);
        fs.inodes[slot].live = bytes.clone();
        fs.inodes[slot].durable = bytes;
        recovers(&fs, &acked, true, seen, "a long slot");
    }

    #[test]
    fn reopened_store_survives_power_loss() {
        let mut seen = Seen::default();
        long_slot(&mut seen);
        for mode in MODES {
            for after in 0.. {
                let disk = Disk::default();
                disk.arm(after, mode);
                let made = disk.init().is_ok();
                let fired = disk.disarm().fired;
                let case = format!("init {mode:?} at {after}");
                recovers(&disk.fs(), &Vec::new(), made, &mut seen, &case);
                if !fired {
                    break;
                }
            }
        }
        for mode in MODES {
            for after in 0.. {
                let disk = Disk::default();
                let store = disk.init().unwrap();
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
                recovers(&disk.fs(), &acked, true, &mut seen, &case);
                if !fault.fired {
                    break;
                }
            }
        }
    }

    fn table(id: u32, columns: u32, data_type: DataType, keys: u32) -> Change {
        let columns: Vec<ColumnDef> = (1..=columns)
            .map(|n| ColumnDef {
                id: FieldId(n),
                name: format!("c{n}"),
                data_type,
                nullable: true,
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

    fn within(disk: &Disk, max: u64, new: bool) -> Result<Store, Error> {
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
            (ErrorCode::LimitExceeded, Some("MAX_STORE_BYTES"), Some(row)),
            "{error}"
        );
    }

    fn corrupt(disk: &Disk, max: u64) {
        let error = within(disk, max, false).err().expect("above the limit");
        assert_eq!(error.code, ErrorCode::Corrupt, "{error}");
        assert!(error.message.contains("MAX_STORE_BYTES"), "{error}");
    }

    /// A change of the catalog that the limit refuses, which leaves the revision as it was.
    fn full(store: &Store, change: Change) {
        let before = store.root().revision();
        let error = write(store, Some(change), 1, &[]).unwrap_err();
        assert_eq!(
            (error.code, error.detail("limit")),
            (ErrorCode::LimitExceeded, Some("MAX_STORE_BYTES")),
            "{error}"
        );
        assert_eq!(store.root().revision(), before);
    }

    /// A store at `max` holding one table and no rows.
    fn created(max: u64, create: Change) -> (Disk, Store) {
        let disk = Disk::default();
        let store = within(&disk, max, true).unwrap();
        write(&store, Some(create), 1, &[]).unwrap();
        (disk, store)
    }

    /// `rows` fill the limit to the byte: the store opens again at it and not below it.
    fn fills(disk: Disk, store: Store, max: u64, rows: &[Vec<Value>]) {
        write(&store, None, 1, rows).unwrap();
        drop(store);
        assert_eq!(within(&disk, max, false).unwrap().root().bytes(), max);
        corrupt(&disk, max - 1);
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
        corrupt(&disk, max - 1);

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
        let store = within(&disk, max, false).unwrap();
        assert_eq!(store.root().bytes(), max);
        exact(&store.root());
        drop(store);
        corrupt(&disk, max - 1);

        // Each row fits its frame: only the sum over the log passes the limit.
        let row = |n| vec![Value::BigInt(n), Value::BigInt(n)];
        let max = entry(2, 0) + 2 * (block(2) + 64);
        let (disk, store) = created(max, table(1, 2, DataType::BigInt, 0));
        write(&store, None, 1, &[row(1)]).unwrap();
        fills(disk, store, max, &[row(2)]);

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
        within(&disk, max, false).unwrap();
        corrupt(&disk, max - 1);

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
        corrupt(&disk, max - 1);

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
        let disk = Disk::default();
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
                    one(),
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
                limits::MAX_STORE_BYTES
            };
            let disk = Disk::default();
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
                    Err(e) if e.detail("limit") == Some("MAX_STORE_BYTES") => {
                        *done.entry("over").or_default() += 1;
                    }
                    Err(_) => *done.entry("refused").or_default() += 1,
                }
                agrees(staged.root(), max, &case);
            }
        }
        assert_eq!(done.len(), 10, "{done:?}");
        assert!(done.values().all(|&n| n > 50), "{done:?}");

        // One statement that fills more than one row block.
        let disk = Disk::default();
        let store = within(&disk, limits::MAX_STORE_BYTES, true).unwrap();
        let create = table(1, 1, DataType::BigInt, 0);
        let rows = vec![vec![Value::Null]; boundsdb_wal::MAX_BATCH + 1];
        write(&store, Some(create), 1, &rows).unwrap();
        assert_eq!(store.root().blocks(TableId(1)).len(), 2);
        agrees(&store.root(), limits::MAX_STORE_BYTES, "two blocks");
        drop(store);
        let store = within(&disk, limits::MAX_STORE_BYTES, false).unwrap();
        agrees(
            &store.root(),
            limits::MAX_STORE_BYTES,
            "two blocks, reopened",
        );
    }
}
