use std::ffi::OsString;
use std::fmt::Display;
use std::fs::TryLockError;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use boundsdb_types::{DatabaseId, Digest, Error, ErrorCode, Revision, limits};
use boundsdb_wal::{
    FRONTIER_BYTES, Frontier, LOG_HEADER_BYTES, LogHeader, MIN_FRAME_BYTES, classify,
};

use crate::boot::{self, BOOT_BYTES, Boot};
use crate::commit::Writer;
use crate::notice::{self, MAX_NOTICES_BYTES};
use crate::replay::{apply_frame, replay};
use crate::{Notice, NoticeKind, Root, Vfs, VfsFile};

const LOCK: &str = "LOCK";
const BOOT: [&str; 2] = ["boot-0", "boot-1"];
pub(crate) const FRONTIER: [&str; 2] = ["frontier-0", "frontier-1"];
pub(crate) const LOG: &str = "log-00000001";
const NOTICES: &str = "notices";
const REQUIRED: [&str; 6] = [LOCK, BOOT[0], BOOT[1], FRONTIER[0], FRONTIER[1], LOG];
const CHECKPOINT: &str = "checkpoint-";
const TMP_BOOT: &str = "tmp-boot";
const TMP_NOTICES: &str = "tmp-notices";
const TMP_FRONTIER: &str = "tmp-frontier";
const HEADER_END: u64 = LOG_HEADER_BYTES as u64;
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(1);

type Lock = Box<dyn VfsFile>;

/// What an init or open found in the store.
pub(crate) struct Opened {
    pub database_id: DatabaseId,
    pub root: Root,
    pub writer: Writer,
    pub notices: Vec<Notice>,
}

fn io_error(what: impl Display, error: io::Error) -> Error {
    Error::new(ErrorCode::IoError, format!("cannot {what}: {error}"))
}

fn invalid(path: &Path, why: &str) -> Error {
    let message = format!("{} {why}", path.display());
    Error::new(ErrorCode::InvalidArgument, message)
}

fn not_empty(path: &Path) -> Error {
    let message = format!("{} is not empty", path.display());
    Error::new(ErrorCode::NotEmpty, message)
}

/// Init replaces no file. Unlike every other failure after `LOCK`, this one names no `doctor` step.
fn taken(path: &Path) -> Error {
    let message = format!(
        "{} exists already and init replaces no file; use a path that does not exist yet",
        path.display()
    );
    Error::new(ErrorCode::NotEmpty, message)
}

fn corrupt(file: &str, what: impl Display) -> Error {
    Error::new(ErrorCode::Corrupt, format!("{file}: {what}")).with("file", file)
}

fn corrupt_at(file: &str, offset: u64, what: &str) -> Error {
    corrupt(file, format!("{what} at offset {offset}")).with("offset", offset)
}

/// The `doctor` step of a message. A path that is not UTF-8 gets no command,
/// because the printed one would name another directory.
pub fn doctor_step(path: &Path) -> String {
    let Some(path) = path.to_str() else {
        return "run `boundsdb doctor` on the directory given to init".into();
    };
    let word = if cfg!(windows) {
        format!("\"{path}\"")
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    };
    format!("run `boundsdb doctor {word}`")
}

fn take(lock: &dyn VfsFile, dir: &Path) -> Result<(), Error> {
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Error::new(
            ErrorCode::DbBusy,
            format!("{} is open in another process or handle", dir.display()),
        ),
        TryLockError::Error(error) => io_error(format!("lock {}", dir.display()), error),
    })
}

/// At most `max` leading bytes of a file, and its full length.
fn read(vfs: &dyn Vfs, dir: &Path, name: &str, max: usize) -> io::Result<(Vec<u8>, u64)> {
    let file = vfs.open(&dir.join(name))?;
    let length = file.length()?;
    let mut bytes = vec![0; length.min(max as u64) as usize];
    file.read_at(&mut bytes, 0)?;
    Ok((bytes, length))
}

/// An opener that locks a new `LOCK` finds no store and lets go.
fn take_new(lock: &dyn VfsFile, dir: &Path, wait: Duration) -> Result<(), Error> {
    let start = Instant::now();
    loop {
        match take(lock, dir) {
            Err(error) if error.code == ErrorCode::DbBusy && start.elapsed() < wait => {
                thread::sleep(Duration::from_millis(10));
            }
            taken => return taken,
        }
    }
}

fn absent_or_damaged(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::InvalidData | ErrorKind::UnexpectedEof
    )
}

fn unreadable(dir: &Path, name: &str, error: io::Error) -> Error {
    io_error(format!("read {}", dir.join(name).display()), error).with("file", name)
}

/// `None` for a missing or damaged file.
fn probe(
    vfs: &dyn Vfs,
    dir: &Path,
    name: &str,
    max: usize,
) -> Result<Option<(Vec<u8>, u64)>, Error> {
    match read(vfs, dir, name, max) {
        Ok(found) => Ok(Some(found)),
        Err(error) if absent_or_damaged(&error) => Ok(None),
        Err(error) => Err(unreadable(dir, name, error)),
    }
}

fn load(vfs: &dyn Vfs, dir: &Path, name: &str, max: usize) -> Result<(Vec<u8>, u64), Error> {
    read(vfs, dir, name, max).map_err(|error| {
        if absent_or_damaged(&error) {
            corrupt(name, error)
        } else {
            unreadable(dir, name, error)
        }
    })
}

fn boot_slot(bytes: &[u8], length: u64, index: usize) -> Option<Boot> {
    Boot::decode(bytes)
        .filter(|slot| length == BOOT_BYTES as u64 && slot.generation % 2 == index as u64)
}

fn names_checkpoint(slot: &Boot) -> bool {
    (slot.checkpoint_revision, slot.checkpoint_length) != (Revision(0), 0)
        || slot.checkpoint_digest != [0; 32]
}

fn frontier_record(
    bytes: &[u8],
    length: u64,
    index: usize,
    database_id: DatabaseId,
) -> Option<Frontier> {
    Frontier::decode(bytes).filter(|record| {
        length == FRONTIER_BYTES as u64
            && record.database_id == database_id
            && record.sequence % 2 == index as u64
    })
}

fn header_digest(header: &[u8], database_id: DatabaseId) -> Option<Digest> {
    LogHeader::decode(header)
        .filter(|(header, _)| header.database_id == database_id)
        .map(|(_, digest)| digest)
}

fn matches_header(record: &Frontier, digest: Digest) -> bool {
    (record.revision, record.log_end, record.frame_digest) == (Revision(0), HEADER_END, digest)
}

fn put(vfs: &dyn Vfs, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), Error> {
    let path = dir.join(name);
    let written = vfs.create(&path).and_then(|file| {
        file.write_at(bytes, 0)?;
        file.sync()
    });
    written.map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => taken(&path),
        _ => io_error(format!("write {}", path.display()), error),
    })
}

fn put_renamed(
    vfs: &dyn Vfs,
    dir: &Path,
    temporary: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(), Error> {
    put(vfs, dir, temporary, bytes)?;
    let names = vfs
        .list(dir)
        .map_err(|error| io_error(format!("list {}", dir.display()), error))?;
    // Ignoring case, as macOS and Windows may when the rename replaces.
    if names.iter().any(|entry| entry.eq_ignore_ascii_case(name)) {
        return Err(taken(&dir.join(name)));
    }
    vfs.rename(&dir.join(temporary), &dir.join(name))
        .map_err(|error| io_error(format!("rename {temporary} to {name}"), error))
}

fn sync_dir(vfs: &dyn Vfs, dir: &Path) -> Result<(), Error> {
    vfs.sync_dir(dir)
        .map_err(|error| io_error(format!("sync the directory {}", dir.display()), error))
}

pub(crate) fn init(
    vfs: &dyn Vfs,
    path: &Path,
    database_id: DatabaseId,
    lock_wait: Duration,
) -> Result<(Lock, PathBuf, Opened), Error> {
    let resolved = match vfs.resolve(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let name = path
                .file_name()
                .ok_or_else(|| invalid(path, "does not name a directory"))?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            vfs.resolve(parent).map(|parent| parent.join(name))
        }
        resolved => resolved,
    };
    let dir = resolved.map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => {
            invalid(path, "has no existing parent directory")
        }
        _ => io_error(format!("resolve {}", path.display()), error),
    })?;
    let Some(parent) = dir.parent() else {
        return Err(invalid(&dir, "cannot hold a database"));
    };

    let existed = match vfs.create_dir(&dir) {
        Ok(()) => false,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => true,
        Err(error) => return Err(io_error(format!("create {}", dir.display()), error)),
    };
    if existed {
        match vfs.list(&dir) {
            Ok(names) if names.is_empty() => {}
            Ok(_) => return Err(not_empty(&dir)),
            // `NotFound` here is a link to nothing.
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Err(invalid(&dir, "is not a directory"));
            }
            Err(error) => return Err(io_error(format!("list {}", dir.display()), error)),
        }
    }

    let lock = vfs
        .create(&dir.join(LOCK))
        .map_err(|error| match error.kind() {
            ErrorKind::AlreadyExists => not_empty(&dir),
            _ => io_error(format!("create LOCK in {}", dir.display()), error),
        })?;
    let unfinished = |mut error: Error| {
        if error.code != ErrorCode::NotEmpty {
            let step = doctor_step(&dir);
            error.message += &format!("; init did not finish, {step} next");
        }
        error
    };
    take_new(&*lock, &dir, lock_wait).map_err(unfinished)?;
    let opened = fill(vfs, parent, &dir, database_id).map_err(unfinished)?;
    Ok((lock, dir, opened))
}

/// Writes every store file of a locked, empty directory.
fn fill(
    vfs: &dyn Vfs,
    parent: &Path,
    dir: &Path,
    database_id: DatabaseId,
) -> Result<Opened, Error> {
    sync_dir(vfs, dir)?;

    let header = LogHeader { database_id }.encode();
    put(vfs, dir, LOG, &header)?;
    let (_, header_digest) = LogHeader::decode(&header).expect("an encoded header decodes");
    for (sequence, name) in (0..).zip(FRONTIER) {
        let record = Frontier {
            database_id,
            sequence,
            revision: Revision(0),
            log_end: HEADER_END,
            frame_digest: header_digest,
        };
        put(vfs, dir, name, &record.encode())?;
    }
    let none = notice::encode(database_id, &[]);
    put_renamed(vfs, dir, TMP_NOTICES, NOTICES, &none)?;
    sync_dir(vfs, dir)?;
    // Boot slots come last: a store whose parent entry is not durable has none.
    sync_dir(vfs, parent).map_err(|mut error| {
        error.message += "; a new store in that parent needs a path that does not exist yet";
        error
    })?;
    for (generation, name) in (0..).zip(BOOT) {
        let slot = Boot {
            database_id,
            generation,
            checkpoint_revision: Revision(0),
            checkpoint_length: 0,
            checkpoint_digest: [0; 32],
        };
        put_renamed(vfs, dir, TMP_BOOT, name, &slot.encode())?;
        sync_dir(vfs, dir)?;
    }
    // Not CORRUPT: a new database has no copy to restore.
    let verified = verify(vfs, dir, limits::MAX_STORE_BYTES).map_err(|mut error| {
        error.code = ErrorCode::IoError;
        error
    });
    Ok(verified?.0)
}

/// The `LOCK` file, held once opened, its length and the names beside it. The
/// length is `None` without a `LOCK`, and nonzero for one that is not a file.
type Locked = (Option<Lock>, Option<u64>, Vec<OsString>);

/// `None` when `LOCK` changed under the opener: the held file is no longer the
/// one named, or a `LOCK` that was not found is listed.
fn lock_and_list(vfs: &dyn Vfs, dir: &Path) -> Result<Option<Locked>, Error> {
    let at_lock = |error| io_error(format!("open LOCK in {}", dir.display()), error);
    let (lock, lock_length) = match vfs.open(&dir.join(LOCK)) {
        Ok(lock) => {
            take(&*lock, dir)?;
            // The directory may have been moved by hand since `LOCK` was opened.
            if !lock.is_at(&dir.join(LOCK)).map_err(at_lock)? {
                return Ok(None);
            }
            let length = lock.length().map_err(at_lock)?;
            (Some(lock), Some(length))
        }
        Err(error) => match error.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory => (None, None),
            ErrorKind::InvalidData => (None, Some(u64::MAX)),
            _ => return Err(at_lock(error)),
        },
    };
    let names = vfs.list(dir).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => foreign(dir),
        _ => io_error(format!("list {}", dir.display()), error),
    })?;
    // An init that ran between those two calls left a `LOCK` to take.
    if lock_length.is_none() && names.iter().any(|name| name == LOCK) {
        return Ok(None);
    }
    Ok(Some((lock, lock_length, names)))
}

/// Open steps 1 to 6 and 8 to 10. Every refusal comes before the first write.
pub(crate) fn open(
    vfs: &dyn Vfs,
    path: &Path,
    max_bytes: u64,
) -> Result<(Lock, PathBuf, Opened), Error> {
    let dir = vfs.resolve(path).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => foreign(path),
        _ => io_error(format!("resolve {}", path.display()), error),
    })?;
    // Both causes share one restart.
    let locked = match lock_and_list(vfs, &dir)? {
        None => lock_and_list(vfs, &dir)?,
        locked => locked,
    };
    let Some((lock, lock_length, names)) = locked else {
        let message = format!("LOCK in {} changed while it was opened", dir.display());
        return Err(Error::new(ErrorCode::DbBusy, message));
    };
    for name in BOOT {
        if let Some((bytes, _)) = probe(vfs, &dir, name, BOOT_BYTES)? {
            boot::check_format(&bytes, name)?;
        }
    }
    let missing = REQUIRED
        .into_iter()
        .find(|required| !names.iter().any(|name| name == required));
    match lock {
        Some(lock) if missing.is_none() => {
            if lock_length != Some(0) {
                return Err(corrupt(LOCK, "is not empty"));
            }
            let (opened, repair) = verify(vfs, &dir, max_bytes)?;
            recover(vfs, &dir, repair)?;
            Ok((lock, dir, opened))
        }
        _ => Err(
            judge(vfs, &dir, &names, lock_length, missing.unwrap_or(LOCK))
                .unwrap_or_else(|unreadable| unreadable),
        ),
    }
}

fn foreign(dir: &Path) -> Error {
    let message = format!("{} is not a BoundsDB database", dir.display());
    Error::new(ErrorCode::NotADatabase, message)
}

fn is_store_name(name: &str) -> bool {
    REQUIRED.contains(&name)
        || matches!(
            name,
            NOTICES | TMP_BOOT | TMP_NOTICES | "tmp-checkpoint" | TMP_FRONTIER
        )
        || name.strip_prefix(CHECKPOINT).is_some_and(|generation| {
            generation.len() == 16
                && generation
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Judges a directory in which a required file is missing.
fn judge(
    vfs: &dyn Vfs,
    dir: &Path,
    names: &[OsString],
    lock_length: Option<u64>,
    missing: &str,
) -> Result<Error, Error> {
    let names: Vec<Option<&str>> = names.iter().map(|name| name.to_str()).collect();
    let has = |wanted: &str| names.contains(&Some(wanted));
    let ours = |name: &Option<&str>| name.is_some_and(is_store_name);
    let checkpoints = || {
        let all = names.iter().flatten().copied();
        all.filter(|name| name.starts_with(CHECKPOINT) && is_store_name(name))
    };
    let starts = |name: &str, magic: &[u8; 8]| {
        probe(vfs, dir, name, 8).map(|found| found.is_some_and(|(bytes, _)| bytes == magic))
    };

    let other_names = !names.iter().all(ours) || lock_length.is_some_and(|length| length > 0);
    let has_magic = || -> Result<bool, Error> {
        let candidates = BOOT
            .into_iter()
            .map(|name| (name, b"BNDSBOOT"))
            .chain([(LOG, b"BNDSLOGS")])
            .chain(checkpoints().map(|name| (name, b"BNDSCKPT")));
        for (name, magic) in candidates {
            if starts(name, magic)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let no_store_file = || !names.iter().any(|name| ours(name) && *name != Some(LOCK));
    if (lock_length.is_none() && no_store_file()) || (other_names && !has_magic()?) {
        return Ok(foreign(dir));
    }

    let unfinished = lock_length == Some(0)
        && BOOT.iter().any(|name| !has(name))
        && init_can_leave(vfs, dir, &names)?;
    if unfinished {
        let message = format!(
            "{}: init did not finish or is still running; run `boundsdb doctor` again when it \
             may be running, otherwise use a path that does not exist yet",
            dir.display()
        );
        return Ok(Error::new(ErrorCode::NotADatabase, message));
    }
    Ok(corrupt(missing, "is missing or is not a regular file"))
}

/// Case (b) of the missing-file rule: every file beside the empty `LOCK` is one
/// that init creates, with content that init can leave.
fn init_can_leave(vfs: &dyn Vfs, dir: &Path, names: &[Option<&str>]) -> Result<bool, Error> {
    let has = |wanted: &str| names.contains(&Some(wanted));
    let others = [
        LOG,
        FRONTIER[0],
        FRONTIER[1],
        NOTICES,
        TMP_NOTICES,
        TMP_BOOT,
    ];
    let created = |name| name == LOCK || BOOT.contains(&name) || others.contains(&name);
    if !names.iter().all(|name| name.is_some_and(created)) {
        return Ok(false);
    }
    let mut database_id = None;
    if let Some(index) = BOOT.iter().position(|name| has(name)) {
        database_id = written_slot(vfs, dir, index)?;
        if database_id.is_none() {
            return Ok(false);
        }
    }
    for name in others.into_iter().filter(|name| has(name)) {
        // `None` here is a name that is not a regular file.
        let Some((bytes, length)) = probe(vfs, dir, name, MAX_NOTICES_BYTES)? else {
            return Ok(false);
        };
        // Without a boot slot, a notices file is checked against its own ID.
        let notices = || {
            let own = || Some(DatabaseId(bytes.get(16..32)?.try_into().ok()?));
            notice::decode(&bytes, database_id.or_else(own)?)
        };
        let left = match name {
            LOG => length <= HEADER_END,
            NOTICES => notices().is_some_and(|records| records.is_empty()),
            TMP_NOTICES => notices().is_none_or(|records| records.is_empty()),
            TMP_BOOT => Boot::decode(&bytes)
                .is_none_or(|slot| slot.generation <= 1 && !names_checkpoint(&slot)),
            _ => bytes
                .get(..FRONTIER_BYTES)
                .and_then(Frontier::decode)
                .is_none_or(|record| record.revision == Revision(0)),
        };
        if !left {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The database ID of the one boot slot left, if it, the log header and both
/// frontier records are what init writes.
fn written_slot(vfs: &dyn Vfs, dir: &Path, index: usize) -> Result<Option<DatabaseId>, Error> {
    let slot = probe(vfs, dir, BOOT[index], BOOT_BYTES)?
        .and_then(|(bytes, length)| boot_slot(&bytes, length, index))
        .filter(|slot| slot.generation <= 1 && !names_checkpoint(slot));
    let Some(slot) = slot else {
        return Ok(None);
    };
    let digest = probe(vfs, dir, LOG, LOG_HEADER_BYTES)?
        .and_then(|(bytes, _)| header_digest(&bytes, slot.database_id));
    let Some(digest) = digest else {
        return Ok(None);
    };
    for (index, name) in FRONTIER.into_iter().enumerate() {
        let record = probe(vfs, dir, name, FRONTIER_BYTES)?
            .and_then(|(bytes, length)| frontier_record(&bytes, length, index, slot.database_id));
        if !record.is_some_and(|record| matches_header(&record, digest)) {
            return Ok(None);
        }
    }
    Ok(Some(slot.database_id))
}

/// What open steps 8 to 10 write.
struct Repair {
    /// Whether bytes follow the last accepted frame.
    tail: bool,
    /// The offset and bytes of the frame opened beyond the newest record.
    frame: Option<(u64, Vec<u8>)>,
    /// The record of the opened frame, or else the newest readable one.
    record: Frontier,
    /// The newest boot slot.
    boot: Boot,
}

/// Replaces `name` with a durable copy. A leftover `temporary` is overwritten.
fn replace(
    vfs: &dyn Vfs,
    dir: &Path,
    temporary: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(), Error> {
    let from = dir.join(temporary);
    // Removed, not truncated: a link left here must not redirect the write.
    let cleared = match vfs.remove(&from) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    let name = dir.join(name);
    cleared
        .and_then(|()| vfs.create_private(&from))
        .and_then(|file| {
            // Before the sync, which then saves these too.
            file.keep_owner_and_mode(&name)?;
            file.write_at(bytes, 0)?;
            file.sync()
        })
        .and_then(|()| vfs.rename(&from, &name))
        .map_err(|error| io_error(format!("replace {}", name.display()), error))?;
    sync_dir(vfs, dir)
}

/// Open steps 8 to 10. What this open read is written again, because a sync
/// that failed earlier may have left it unsaved.
fn recover(vfs: &dyn Vfs, dir: &Path, repair: Repair) -> Result<(), Error> {
    let Repair {
        tail,
        frame,
        record,
        boot,
    } = repair;
    let slot = FRONTIER[(record.sequence % 2) as usize];
    let at = |name: &str| {
        let what = format!("write {}", dir.join(name).display());
        move |error| io_error(what, error)
    };
    let log = vfs.open(&dir.join(LOG)).map_err(at(LOG))?;
    if tail {
        log.truncate(record.log_end)
            .and_then(|()| log.sync())
            .map_err(at(LOG))?;
    }
    match frame {
        Some((offset, bytes)) => {
            log.write_at(&bytes, offset)
                .and_then(|()| log.sync())
                .map_err(at(LOG))?;
            vfs.open(&dir.join(slot))
                .and_then(|file| {
                    file.write_at(&record.encode(), 0)?;
                    // A damaged slot may be longer than a record.
                    file.truncate(FRONTIER_BYTES as u64)?;
                    file.sync()
                })
                .map_err(at(slot))?;
        }
        None => replace(vfs, dir, TMP_FRONTIER, slot, &record.encode())?,
    }
    let name = BOOT[(boot.generation % 2) as usize];
    replace(vfs, dir, TMP_BOOT, name, &boot.encode())
}

/// Open steps 2 to 6 for a store without a checkpoint. No file is changed.
fn verify(vfs: &dyn Vfs, dir: &Path, max_bytes: u64) -> Result<(Opened, Repair), Error> {
    let slot = |index: usize| {
        let name = BOOT[index];
        let (bytes, length) = load(vfs, dir, name, BOOT_BYTES)?;
        let slot = boot_slot(&bytes, length, index).ok_or_else(|| corrupt(name, "is damaged"))?;
        if names_checkpoint(&slot) {
            return Err(corrupt(name, "names a checkpoint that cannot be verified"));
        }
        Ok(slot)
    };
    let (first, second) = (slot(0)?, slot(1)?);
    let database_id = first.database_id;
    if second.database_id != database_id {
        return Err(corrupt(BOOT[1], "belongs to another database"));
    }
    if first.generation.abs_diff(second.generation) != 1 {
        return Err(corrupt(
            BOOT[1],
            "does not hold the neighbouring generation",
        ));
    }

    let record = |index: usize| {
        let (bytes, length) = load(vfs, dir, FRONTIER[index], FRONTIER_BYTES)?;
        Ok::<_, Error>(frontier_record(&bytes, length, index, database_id))
    };
    let records = [record(0)?, record(1)?];
    let newest =
        match records {
            [Some(a), Some(b)] if a.sequence.abs_diff(b.sequence) == 1 => {
                if a.sequence > b.sequence { a } else { b }
            }
            [Some(only), None] | [None, Some(only)] => only,
            _ => return Err(corrupt("frontier", "no usable pair of records")),
        };
    // Far past any store lifetime; the next sequences must not overflow.
    if newest.sequence > u64::MAX / 2 {
        return Err(corrupt("frontier", "a sequence is out of range"));
    }

    let at_log = |error: io::Error| {
        if absent_or_damaged(&error) {
            corrupt(LOG, error)
        } else {
            unreadable(dir, LOG, error)
        }
    };
    let log = vfs.open(&dir.join(LOG)).map_err(at_log)?;
    let log_bytes = log.length().map_err(at_log)?;
    let mut read = |offset: u64, length: usize| {
        let mut bytes = vec![0; length];
        log.read_at(&mut bytes, offset).map_err(at_log)?;
        Ok(bytes)
    };
    let header = read(0, log_bytes.min(HEADER_END) as usize)?;
    let digest =
        header_digest(&header, database_id).ok_or_else(|| corrupt_at(LOG, 0, "damaged header"))?;
    if log_bytes < newest.log_end {
        return Err(corrupt_at(LOG, log_bytes, "the log is short"));
    }
    let (mut root, mut identities) = replay(&mut read, digest, &newest, &records, max_bytes)?;

    // Two frames of any size fit, and two are enough to refuse.
    let max_frame = MIN_FRAME_BYTES + limits::MAX_TRANSACTION_BYTES as u64;
    let rest = (log_bytes - newest.log_end).min(2 * max_frame);
    let mut after = read(newest.log_end, rest as usize)?;
    let next = root.revision().0 + 1;
    let found = classify(&after, newest.frame_digest, Revision(next));
    if found.frames > 1 {
        return Err(corrupt(
            "frontier",
            "two or more frames follow the newest record",
        ));
    }
    if found.frames == 0
        && let Some(index) = records.iter().position(Option::is_none)
    {
        return Err(corrupt(FRONTIER[index], "the record is damaged"));
    }
    let mut record = newest;
    let mut frame = None;
    if found.frames == 1 {
        after.truncate(found.length);
        let log_end = newest.log_end + found.length as u64;
        if log_end - HEADER_END > limits::MAX_LOG_SINCE_CHECKPOINT {
            return Err(corrupt_at(LOG, newest.log_end, "more log than the limit"));
        }
        let frame_digest = apply_frame(
            &mut root,
            &mut identities,
            &after,
            newest.log_end,
            next,
            newest.frame_digest,
        )?;
        record = Frontier {
            database_id,
            sequence: newest.sequence + 1,
            revision: Revision(next),
            log_end,
            frame_digest,
        };
        frame = Some((newest.log_end, after));
    }
    let repair = Repair {
        tail: log_bytes > record.log_end,
        frame,
        record,
        boot: if first.generation > second.generation {
            first
        } else {
            second
        },
    };

    let (bytes, length) = probe(vfs, dir, NOTICES, MAX_NOTICES_BYTES)?.unwrap_or_default();
    let notices = notice::decode(&bytes, database_id)
        .filter(|_| length == bytes.len() as u64)
        .unwrap_or_else(|| {
            vec![Notice {
                kind: NoticeKind::NoticesDamaged,
                slot: 0,
                revision: record.revision,
                offset: 0,
                length: 0,
            }]
        });
    let writer = Writer {
        log_end: record.log_end,
        checkpoint_end: HEADER_END,
        sequence: record.sequence,
        digest: record.frame_digest,
        identities,
        read_only: false,
    };
    let opened = Opened {
        database_id,
        root,
        writer,
        notices,
    };
    Ok((opened, repair))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::StdVfs;

    type Hook = Box<dyn FnOnce() + Send>;

    /// `StdVfs` with faults.
    #[derive(Default)]
    struct Faults {
        /// How often a `LOCK` is found taken.
        busy: usize,
        /// Which rename fails, counted from one.
        refused_rename: usize,
        renames: AtomicUsize,
        unreadable: &'static str,
        /// How many opens of the unreadable file still succeed.
        readable: AtomicUsize,
        /// A file that is no longer there.
        gone: &'static str,
        /// The first open of `LOCK` finds none and runs a whole init, whose
        /// lock is kept when `true`.
        appearing: Mutex<Option<bool>>,
        held: Mutex<Option<Lock>>,
        /// Which opens of `LOCK`, counted from zero, find none.
        hidden: &'static [usize],
        lock_opens: AtomicUsize,
        /// How often the held `LOCK` is not the one named.
        moved: Arc<AtomicUsize>,
        lock_fails: bool,
        /// Runs at the start of the first lock call on an opened `LOCK`.
        on_lock: Mutex<Option<Hook>>,
        /// Another process creates `LOCK` just before init does.
        raced_lock: bool,
        identity_fails: bool,
        /// A directory whose sync fails.
        unsynced: PathBuf,
        /// Runs after the first listing.
        after_list: Mutex<Option<Hook>>,
        directory_renames: AtomicUsize,
        /// Sets owner and group of a new file in place of `fchown`.
        #[cfg(unix)]
        chown: Option<crate::vfs::Chown>,
    }

    struct Contested {
        file: Lock,
        busy: AtomicUsize,
        moved: Arc<AtomicUsize>,
        fails: bool,
        on_lock: Mutex<Option<Hook>>,
        identity_fails: bool,
        #[cfg(unix)]
        chown: Option<(fs::File, crate::vfs::Chown)>,
    }

    /// The mode of each file that a set `chown` is about to change. One test sets it.
    #[cfg(unix)]
    static FOUND: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    fn count_down(left: &AtomicUsize) -> bool {
        let taken = |left: usize| left.checked_sub(1);
        left.try_update(SeqCst, SeqCst, taken).is_ok()
    }

    impl VfsFile for Contested {
        fn try_lock(&self) -> Result<(), TryLockError> {
            if let Some(hook) = self.on_lock.lock().unwrap().take() {
                hook();
            }
            if self.fails {
                return Err(TryLockError::Error(io::Error::other("injected")));
            }
            if count_down(&self.busy) {
                return Err(TryLockError::WouldBlock);
            }
            self.file.try_lock()
        }
        fn is_at(&self, path: &Path) -> io::Result<bool> {
            if self.identity_fails {
                return Err(io::Error::other("injected"));
            }
            if count_down(&self.moved) {
                return Ok(false);
            }
            self.file.is_at(path)
        }
        fn length(&self) -> io::Result<u64> {
            self.file.length()
        }
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
            self.file.read_at(buffer, offset)
        }
        fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
            self.file.write_at(data, offset)
        }
        fn sync(&self) -> io::Result<()> {
            self.file.sync()
        }
        fn truncate(&self, length: u64) -> io::Result<()> {
            self.file.truncate(length)
        }
        fn keep_owner_and_mode(&self, of: &Path) -> io::Result<()> {
            #[cfg(unix)]
            if let Some((file, chown)) = &self.chown {
                use std::os::unix::fs::MetadataExt;
                FOUND.lock().unwrap().push(file.metadata()?.mode());
                return crate::vfs::keep_owner_and_mode_with(file, of, *chown);
            }
            self.file.keep_owner_and_mode(of)
        }
    }

    impl Faults {
        fn contested(&self, file: Lock, on_lock: Option<Hook>) -> Box<Contested> {
            Box::new(Contested {
                file,
                busy: self.busy.into(),
                moved: self.moved.clone(),
                fails: self.lock_fails,
                on_lock: Mutex::new(on_lock),
                identity_fails: self.identity_fails,
                #[cfg(unix)]
                chown: None,
            })
        }
    }

    impl Vfs for Faults {
        fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
            StdVfs.resolve(path)
        }
        fn create_dir(&self, path: &Path) -> io::Result<()> {
            StdVfs.create_dir(path)
        }
        fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            if !path.ends_with(LOCK) {
                return StdVfs.create(path);
            }
            if self.raced_lock {
                StdVfs.create(path)?;
            }
            let on_lock = self.on_lock.lock().unwrap().take();
            Ok(self.contested(StdVfs.create(path)?, on_lock))
        }
        fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            let made = StdVfs.create_private(path)?;
            #[cfg(unix)]
            if let Some(chown) = self.chown {
                let file = fs::File::options().read(true).write(true).open(path)?;
                let mut found = self.contested(made, None);
                found.chown = Some((file, chown));
                return Ok(found);
            }
            Ok(made)
        }
        fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            let is = |name: &str| path.file_name().is_some_and(|file| file == name);
            if is(self.gone) {
                return Err(ErrorKind::NotFound.into());
            }
            if is(self.unreadable) && !count_down(&self.readable) {
                return Err(io::Error::other("injected"));
            }
            if !is(LOCK) {
                return StdVfs.open(path);
            }
            if let Some(keep) = self.appearing.lock().unwrap().take() {
                let dir = path.parent().unwrap();
                let (lock, ..) = init(&StdVfs, dir, ID, LOCK_WAIT).unwrap();
                *self.held.lock().unwrap() = keep.then_some(lock);
                return Err(ErrorKind::NotFound.into());
            }
            if self.hidden.contains(&self.lock_opens.fetch_add(1, SeqCst)) {
                return Err(ErrorKind::NotFound.into());
            }
            let on_lock = self.on_lock.lock().unwrap().take();
            Ok(self.contested(StdVfs.open(path)?, on_lock))
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if self.renames.fetch_add(1, SeqCst) + 1 == self.refused_rename {
                return Err(io::Error::other("injected"));
            }
            if from.is_dir() {
                self.directory_renames.fetch_add(1, SeqCst);
            }
            StdVfs.rename(from, to)
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            StdVfs.remove(path)
        }
        fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
            let names = StdVfs.list(path);
            if let Some(hook) = self.after_list.lock().unwrap().take() {
                hook();
            }
            names
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            if path == self.unsynced {
                return Err(io::Error::other("injected"));
            }
            StdVfs.sync_dir(path)
        }
    }

    const ID: DatabaseId = DatabaseId([1; 16]);

    fn open(vfs: &dyn Vfs, path: &Path) -> Result<(Lock, PathBuf, Opened), Error> {
        super::open(vfs, path, limits::MAX_STORE_BYTES)
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let name = format!("boundsdb-store-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Temp(StdVfs.resolve(&path).unwrap())
        }

        fn store(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            init(&StdVfs, &path, ID, LOCK_WAIT).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn refused<T>(result: Result<T, Error>) -> Error {
        let error = result.err().expect("a refusal");
        let said = format!("{error} {}", error.action()).to_lowercase();
        for advice in ["remov", "delet", "empty the"] {
            assert!(!said.contains(advice), "{said}");
        }
        error
    }

    #[test]
    fn a_store_finished_later_is_never_offered_for_removal() {
        let temp = Temp::new("later");
        // An `open` between init's creation of `LOCK` and its lock call.
        let dir = temp.0.join("db");
        let seen = Arc::new(Mutex::new(None));
        let (found, path) = (seen.clone(), dir.clone());
        let on_lock: Hook = Box::new(move || {
            *found.lock().unwrap() = Some(refused(open(&StdVfs, &path)));
        });
        let vfs = Faults {
            on_lock: Mutex::new(Some(on_lock)),
            ..Faults::default()
        };
        init(&vfs, &dir, ID, LOCK_WAIT).unwrap();
        let early = seen.lock().unwrap().take().unwrap();

        // An init of a nested path between the listing and the judgement of `open`.
        let outer = temp.0.join("outer");
        fs::create_dir(&outer).unwrap();
        fs::write(outer.join(LOCK), "").unwrap();
        let path = outer.join("db");
        let nested: Hook = Box::new(move || {
            init(&StdVfs, &path, ID, LOCK_WAIT).unwrap();
        });
        let vfs = Faults {
            after_list: Mutex::new(Some(nested)),
            ..Faults::default()
        };
        let late = refused(open(&vfs, &outer));

        for (error, store) in [(early, dir), (late, outer.join("db"))] {
            assert_eq!(error.code, ErrorCode::NotADatabase, "{error}");
            let next = "otherwise use a path that does not exist yet";
            assert!(error.message.ends_with(next), "{error}");
            open(&StdVfs, &store).unwrap();
        }
    }

    #[test]
    fn contested_new_lock() {
        let temp = Temp::new("contested");
        let lets_go = Faults {
            busy: 3,
            ..Faults::default()
        };
        init(&lets_go, &temp.0.join("lets-go"), ID, LOCK_WAIT).unwrap();
        let once = Arc::new(Faults {
            busy: 1,
            ..Faults::default()
        });
        crate::Store::init(once, &temp.0.join("public"), Default::default(), ID).unwrap();

        // Finite, so that an init that never gives up fails here and does not hang.
        let keeps = Faults {
            busy: 1000,
            ..Faults::default()
        };
        let dir = temp.0.join("keeps it's");
        fs::create_dir(&dir).unwrap();
        let wait = Duration::from_millis(30);
        let start = Instant::now();
        let error = refused(init(&keeps, &dir, ID, wait));
        assert!(start.elapsed() >= wait);
        assert_eq!(error.code, ErrorCode::DbBusy);
        // Nothing is written or renamed before the lock is held.
        assert_eq!(StdVfs.list(&dir).unwrap(), [LOCK]);
        assert_eq!(keeps.renames.load(SeqCst), 0);
        assert_eq!(LOCK_WAIT, Duration::from_secs(1));

        // A file that vanishes before the final check.
        let lost = Faults {
            gone: BOOT[1],
            ..Faults::default()
        };
        let failed = refused(init(&lost, &temp.0.join("lost"), ID, LOCK_WAIT));
        assert_eq!(
            (failed.code, failed.detail("file")),
            (ErrorCode::IoError, Some(BOOT[1])),
            "{failed}"
        );
        let action = failed.action();
        assert!(action.contains("follow the message if it names a step"));
        assert!(failed.message.contains("run `boundsdb doctor"), "{failed}");

        let quoted = if cfg!(windows) {
            format!("\"{}\"", dir.display())
        } else {
            format!("'{}/keeps it'\\''s'", temp.0.display())
        };
        let next = format!("init did not finish, run `boundsdb doctor {quoted}` next");
        assert!(error.message.ends_with(&next), "{error}");

        let raced = Faults {
            raced_lock: true,
            ..Faults::default()
        };
        let error = refused(init(&raced, &temp.0.join("raced"), ID, LOCK_WAIT));
        assert_eq!(error.code, ErrorCode::NotEmpty);

        let renaming = Faults {
            refused_rename: 1,
            ..Faults::default()
        };
        let error = refused(init(&renaming, &temp.0.join("renaming"), ID, LOCK_WAIT));
        assert_eq!(error.code, ErrorCode::IoError);
        let message = error.message;
        assert!(message.contains("tmp-notices"), "{message}");
        assert!(
            message.contains("init did not finish, run `boundsdb doctor"),
            "{message}"
        );

        // A command cannot name a path that is not UTF-8.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let odd = temp.0.join(std::ffi::OsStr::from_bytes(b"odd\xff"));
            let error = refused(init(&keeps, &odd, ID, Duration::ZERO));
            let next =
                "init did not finish, run `boundsdb doctor` on the directory given to init next";
            assert!(error.message.ends_with(next), "{error}");
        }
    }

    #[test]
    fn lock_that_appears_is_opened_again() {
        let temp = Temp::new("appears");
        let appearing = |name: &str, keep| {
            let dir = temp.0.join(name);
            fs::create_dir(&dir).unwrap();
            let vfs = Faults {
                appearing: Mutex::new(Some(keep)),
                ..Faults::default()
            };
            open(&vfs, &dir).map(|(.., opened)| opened.database_id)
        };
        assert_eq!(appearing("done", false), Ok(ID));
        assert_eq!(refused(appearing("running", true)).code, ErrorCode::DbBusy);

        let faults = |hidden, moved: usize| Faults {
            hidden,
            moved: Arc::new(moved.into()),
            ..Faults::default()
        };
        let dir = temp.store("hidden");
        open(&faults(&[0], 0), &dir).unwrap();
        // Both causes share one restart; a third try would succeed.
        for (hidden, moved) in [(&[0, 1][..], 0), (&[1], 1), (&[0], 1)] {
            let error = refused(open(&faults(hidden, moved), &dir));
            assert_eq!(error.code, ErrorCode::DbBusy, "{hidden:?} {moved}: {error}");
        }
    }

    #[test]
    fn open_never_waits_for_a_lock() {
        let temp = Temp::new("nowait");
        let once = Faults {
            busy: 1,
            ..Faults::default()
        };
        let error = refused(open(&once, &temp.store("held")));
        assert_eq!(error.code, ErrorCode::DbBusy);
    }

    #[cfg(unix)]
    #[test]
    fn renamed_directory_never_gives_a_second_handle() {
        let temp = Temp::new("renamed");
        // A `LOCK` that is opened and not yet locked.
        let dir = temp.0.join("db");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(LOCK), "").unwrap();
        let second = Arc::new(Mutex::new(None));
        let (handle, path, away) = (second.clone(), dir.clone(), temp.0.join("away"));
        let on_lock: Hook = Box::new(move || {
            fs::rename(&path, away).unwrap();
            let (lock, ..) = init(&StdVfs, &path, ID, LOCK_WAIT).unwrap();
            *handle.lock().unwrap() = Some(lock);
        });
        let opener = Faults {
            on_lock: Mutex::new(Some(on_lock)),
            ..Faults::default()
        };
        let error = refused(open(&opener, &dir));
        assert_eq!(error.code, ErrorCode::DbBusy, "{error}");
        assert!(second.lock().unwrap().is_some());

        // One mismatch is restarted; a second one is not, though a third try would succeed.
        let moved = |times: usize| Faults {
            moved: Arc::new(times.into()),
            ..Faults::default()
        };
        let whole = temp.store("whole");
        open(&moved(1), &whole).unwrap();
        let error = refused(open(&moved(2), &whole));
        assert_eq!(error.code, ErrorCode::DbBusy, "{error}");

        let lock = whole.join(LOCK);
        let held = StdVfs.open(&lock).unwrap();
        assert!(held.is_at(&lock).unwrap());
        fs::remove_file(&lock).unwrap();
        fs::write(&lock, "").unwrap();
        assert!(!held.is_at(&lock).unwrap());
        assert!(!held.is_at(&whole.join("absent")).unwrap());
        // A name too long for the file system is neither the same nor absent.
        assert!(held.is_at(&whole.join("x".repeat(300))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn init_moves_no_directory() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = Temp::new("unmoved");
        let dir = temp.0.join("db");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
        let identity = |dir: &Path| {
            let found = fs::metadata(dir).unwrap();
            (found.ino(), found.mode())
        };
        let before = identity(&dir);
        let path = dir.clone();
        let appear: Hook = Box::new(move || {
            init(&StdVfs, &path.join("inner"), ID, LOCK_WAIT).unwrap();
            fs::write(path.join("notes.txt"), "keep").unwrap();
        });
        let vfs = Faults {
            after_list: Mutex::new(Some(appear)),
            ..Faults::default()
        };
        init(&vfs, &dir, ID, LOCK_WAIT).unwrap();

        assert_eq!(identity(&dir), before);
        open(&StdVfs, &dir.join("inner")).unwrap();
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"keep");
        assert!(vfs.renames.load(SeqCst) > 0);
        assert_eq!(vfs.directory_renames.load(SeqCst), 0);

        // A name that init writes, final or temporary, is never replaced.
        let writes = [
            (LOG, LOG),
            (FRONTIER[0], FRONTIER[0]),
            (FRONTIER[1], FRONTIER[1]),
            (TMP_NOTICES, TMP_NOTICES),
            (NOTICES, NOTICES),
            (TMP_BOOT, TMP_BOOT),
            (BOOT[0], BOOT[0]),
            (BOOT[1], BOOT[1]),
            // macOS and Windows may take this for `notices`.
            ("Notices", NOTICES),
        ];
        for (case, (made, named)) in writes.into_iter().enumerate() {
            let dir = temp.0.join(format!("taken-{case}"));
            fs::create_dir(&dir).unwrap();
            let file = dir.join(made);
            let path = file.clone();
            let appear: Hook = Box::new(move || fs::write(path, "keep").unwrap());
            let vfs = Faults {
                after_list: Mutex::new(Some(appear)),
                ..Faults::default()
            };
            let error = refused(init(&vfs, &dir, ID, LOCK_WAIT));
            assert_eq!(error.code, ErrorCode::NotEmpty, "{made}: {error}");
            let name = dir.join(named).display().to_string();
            assert!(error.message.contains(&name), "{made}: {error}");
            let next = "use a path that does not exist yet";
            assert!(error.message.ends_with(next), "{made}: {error}");
            assert!(!error.message.contains("doctor"), "{made}: {error}");
            assert_eq!(fs::read(&file).unwrap(), b"keep", "{made}");
        }
    }

    #[test]
    fn injected_read_errors_are_io_errors() {
        let temp = Temp::new("unread");
        let check = |dir: &Path, unreadable, readable: usize| {
            let vfs = Faults {
                unreadable,
                readable: readable.into(),
                ..Faults::default()
            };
            let error = refused(open(&vfs, dir));
            assert_eq!(
                (error.code, error.detail("file")),
                (ErrorCode::IoError, Some(unreadable)),
                "{error}"
            );
        };
        let whole = temp.store("whole");
        for name in [NOTICES, BOOT[1], FRONTIER[0], LOG] {
            check(&whole, name, 0);
        }
        let unread = Faults {
            unreadable: NOTICES,
            ..Faults::default()
        };
        let gone = Faults {
            gone: BOOT[1],
            ..Faults::default()
        };
        for (name, vfs) in [("unread", unread), ("gone", gone)] {
            let error = refused(init(&vfs, &temp.0.join(name), ID, LOCK_WAIT));
            assert_eq!(error.code, ErrorCode::IoError, "{error}");
        }
        let fails = Faults {
            lock_fails: true,
            ..Faults::default()
        };
        assert_eq!(refused(open(&fails, &whole)).code, ErrorCode::IoError);
        let error = refused(init(&fails, &temp.0.join("lock"), ID, LOCK_WAIT));
        assert_eq!(error.code, ErrorCode::IoError, "{error}");
        let unidentified = Faults {
            identity_fails: true,
            ..Faults::default()
        };
        let error = refused(open(&unidentified, &whole));
        assert_eq!(error.code, ErrorCode::IoError, "{error}");

        let unsynced = Faults {
            unsynced: temp.0.clone(),
            ..Faults::default()
        };
        // The parent is synced whether init made PATH or found it.
        for (name, existed) in [("unsynced", false), ("premade", true)] {
            let dir = temp.0.join(name);
            if existed {
                fs::create_dir(&dir).unwrap();
            }
            let error = refused(init(&unsynced, &dir, ID, LOCK_WAIT));
            assert_eq!(error.code, ErrorCode::IoError, "{error}");
            let names = StdVfs.list(&dir).unwrap();
            let slot = |name: &OsString| name.to_string_lossy().contains("boot");
            assert!(!names.iter().any(slot), "{names:?}");
            assert!(names.iter().any(|name| name == LOCK), "{names:?}");
            let quoted = if cfg!(windows) {
                format!("\"{}\"", dir.display())
            } else {
                format!("'{}'", dir.display())
            };
            let next = format!("init did not finish, run `boundsdb doctor {quoted}` next");
            assert!(error.message.ends_with(&next), "{error}");
            let advice = "a path that does not exist yet";
            assert!(error.message.contains(advice), "{error}");
        }
        // The message names the parent, so its `doctor` step must say which directory.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let odd = temp.0.join(std::ffi::OsStr::from_bytes(b"odd\xff"));
            let error = refused(init(&unsynced, &odd, ID, LOCK_WAIT));
            let next = "run `boundsdb doctor` on the directory given to init next";
            assert!(error.message.ends_with(next), "{error}");
        }

        // The second open of the slot is the one that judges what init left.
        let one = temp.store("one-slot");
        fs::remove_file(one.join(BOOT[1])).unwrap();
        for (name, readable) in [(BOOT[0], 0), (BOOT[0], 1), (FRONTIER[0], 0), (LOG, 0)] {
            check(&one, name, readable);
        }

        // The checks for a commit, then for a magic beside a foreign name.
        let partial = temp.store("partial");
        for name in BOOT {
            fs::remove_file(partial.join(name)).unwrap();
        }
        for name in ["tmp-notices", "tmp-boot"] {
            fs::write(partial.join(name), "").unwrap();
        }
        for name in [FRONTIER[1], LOG, NOTICES, "tmp-notices", "tmp-boot"] {
            check(&partial, name, 0);
        }
        fs::write(partial.join("notes.txt"), "keep").unwrap();
        check(&partial, LOG, 0);
    }

    #[cfg(unix)]
    #[test]
    fn replaced_slots_keep_mode_and_owner() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};

        let temp = Temp::new("kept");
        let dir = temp.store("db");
        let own = fs::metadata(&dir).unwrap().gid();
        // Another group of this user if there is one; another owner would need root.
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let groups = status.lines().find_map(|line| line.strip_prefix("Groups:"));
        let mut groups = groups.unwrap_or_default().split_whitespace();
        let other = groups.find_map(|group| group.parse().ok().filter(|&g| g != own));
        let slots = [BOOT[0], BOOT[1], FRONTIER[0], FRONTIER[1]].map(|name| dir.join(name));
        for slot in &slots {
            fs::set_permissions(slot, fs::Permissions::from_mode(0o620)).unwrap();
            chown(slot, None, other).unwrap();
        }
        let files = || {
            slots.each_ref().map(|slot| {
                let found = fs::metadata(slot).unwrap();
                (found.mode() & 0o7777, found.uid(), found.gid(), found.ino())
            })
        };
        let before = files();
        let chown = |chown| Faults {
            chown: Some(chown),
            ..Faults::default()
        };
        let broken = chown(|_, _, _| Err(io::Error::other("injected")));
        assert_eq!(refused(open(&broken, &dir)).code, ErrorCode::IoError);
        assert_eq!(files(), before);

        open(&StdVfs, &dir).unwrap();
        let after = files();
        let kept =
            |found: [(u32, u32, u32, u64); 4]| found.map(|(mode, uid, gid, _)| (mode, uid, gid));
        assert_eq!(kept(after), kept(before));
        // One boot slot and one frontier slot were replaced.
        let replaced = before.iter().zip(&after).filter(|(a, b)| a.3 != b.3);
        assert_eq!(replaced.count(), 2);

        // A refused owner: the group, set on its own, is still kept.
        let unowned = chown(|file, uid, gid| match gid {
            None => Err(ErrorKind::PermissionDenied.into()),
            Some(_) => std::os::unix::fs::fchown(file, uid, gid),
        });
        open(&unowned, &dir).unwrap();
        assert_eq!(kept(files()), kept(before));
        // The temporary file of a slot is never open to group and others.
        let found = std::mem::take(&mut *FOUND.lock().unwrap());
        let private = found.iter().all(|mode| mode & 0o077 == 0);
        assert!(found.len() == 3 && private, "{found:?}");

        // The group cannot be set, refused or unmapped in a container (EINVAL): the open
        // succeeds, and a group that differs gets no more than others do.
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let denied = chown(|_, _, _| {
            CALLS.fetch_add(1, SeqCst);
            Err(ErrorKind::PermissionDenied.into())
        });
        let unmapped = chown(|_, _, _| {
            CALLS.fetch_add(1, SeqCst);
            Err(ErrorKind::InvalidInput.into())
        });
        for faults in [&denied, &unmapped] {
            for (group, mode) in [
                (other, if other.is_some() { 0o600 } else { 0o620 }),
                (Some(own), 0o620),
            ] {
                for slot in &slots {
                    fs::set_permissions(slot, fs::Permissions::from_mode(0o620)).unwrap();
                    std::os::unix::fs::chown(slot, None, group).unwrap();
                }
                let last = files();
                open(faults, &dir).unwrap();
                let replaced = last.iter().zip(files()).filter(|(a, b)| a.3 != b.3);
                let modes: Vec<u32> = replaced.map(|(_, new)| new.0).collect();
                assert_eq!(modes, [mode; 2]);
                // Owner and group of both replaced slots, each on its own.
                assert_eq!(CALLS.swap(0, SeqCst), 4);
            }
        }

        another_owner(&temp.0);
    }

    /// The order of the calls, which a recording `chown` notes, and a file of another owner.
    #[cfg(unix)]
    fn another_owner(dir: &Path) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        type Call = (Option<u32>, Option<u32>, u32);
        static SEEN: Mutex<Vec<Call>> = Mutex::new(Vec::new());
        let record: crate::vfs::Chown = |file, uid, gid| {
            let mode = file.metadata()?.mode();
            SEEN.lock().unwrap().push((uid, gid, mode));
            Ok(())
        };
        let make = |name: &str, mode| {
            let path = dir.join(name);
            let file = fs::File::create_new(&path).unwrap();
            file.set_permissions(fs::Permissions::from_mode(mode))
                .unwrap();
            (path, file)
        };
        let ((own, _), (_, file)) = (make("own", 0o620), make("mine", 0o600));
        // The owner comes last, when the mode is already complete; 0620 is cut before that.
        crate::vfs::keep_owner_and_mode_with(&file, &own, record).unwrap();
        let last = std::mem::take(&mut *SEEN.lock().unwrap()).pop();
        assert_eq!(last.unwrap().2 & 0o7777, 0o620);

        let theirs = Path::new("/etc/passwd");
        let (old, mine) = (fs::metadata(theirs).unwrap(), file.metadata().unwrap());
        // A group that cannot be kept gets what others get. This needs another group than
        // ours at `theirs`; with the same one nothing is cut.
        crate::vfs::keep_owner_and_mode_with(&file, theirs, |_, _, _| {
            Err(ErrorKind::PermissionDenied.into())
        })
        .unwrap();
        assert_eq!(file.metadata().unwrap().mode(), old.mode());

        if old.uid() == mine.uid() {
            eprintln!("skipped: this user owns {}", theirs.display());
            return;
        }
        crate::vfs::keep_owner_and_mode_with(&file, theirs, record).unwrap();
        let seen = SEEN.lock().unwrap();
        let ids: Vec<_> = seen.iter().map(|&(uid, gid, _)| (uid, gid)).collect();
        let gid = (old.gid() != mine.gid()).then_some(old.gid());
        assert_eq!(ids, [(None, gid), (Some(old.uid()), None)]);
    }

    #[test]
    fn sealed_records_are_never_unfinished() {
        let temp = Temp::new("sealed");
        let other = DatabaseId([2; 16]);
        let header = |database_id| LogHeader { database_id }.encode();
        let digest = |database_id| LogHeader::decode(&header(database_id)).unwrap().1;
        let slot = Boot {
            database_id: ID,
            generation: 0,
            checkpoint_revision: Revision(0),
            checkpoint_length: 0,
            checkpoint_digest: [0; 32],
        };
        let record = Frontier {
            database_id: ID,
            sequence: 0,
            revision: Revision(0),
            log_end: HEADER_END,
            frame_digest: digest(ID),
        };
        let longer = |bytes: &[u8]| [bytes, &[0]].concat();
        let note = Notice {
            kind: NoticeKind::TailDiscarded,
            slot: 0,
            revision: Revision(7),
            offset: HEADER_END,
            length: 5,
        };
        let noted = notice::encode(ID, &[note]);
        let checkpoints = [
            Boot {
                checkpoint_revision: Revision(9),
                ..slot
            },
            Boot {
                checkpoint_length: 1,
                ..slot
            },
            Boot {
                checkpoint_digest: [1; 32],
                ..slot
            },
            Boot {
                generation: 2,
                ..slot
            },
        ];

        // A new store cut down to its first `slots` boot slots.
        let made = AtomicUsize::new(0);
        let cut = |slots: usize| {
            let dir = temp.store(&made.fetch_add(1, SeqCst).to_string());
            for name in &BOOT[slots..] {
                fs::remove_file(dir.join(name)).unwrap();
            }
            dir
        };
        let is_corrupt = |dir: &Path, case: &str| {
            let error = refused(open(&StdVfs, dir));
            assert_eq!(error.code, ErrorCode::Corrupt, "{case}: {error}");
        };
        let denies = |slots: usize, files: &[(&str, &[u8])]| {
            let dir = cut(slots);
            for (name, bytes) in files {
                fs::write(dir.join(name), bytes).unwrap();
            }
            is_corrupt(&dir, &format!("{slots} slots, {files:?}"));
        };
        for slots in [0, 1] {
            let left = refused(open(&StdVfs, &cut(slots)));
            assert_eq!(left.code, ErrorCode::NotADatabase, "{left}");

            for wrong in checkpoints {
                let name = if slots == 0 { "tmp-boot" } else { BOOT[0] };
                denies(slots, &[(name, &wrong.encode())]);
            }
            for name in [
                "tmp-checkpoint",
                "tmp-frontier",
                "checkpoint-0000000000000001",
                "notes.txt",
            ] {
                denies(slots, &[(name, b"")]);
            }
            for notices in [&noted[..], b"", &longer(&notice::encode(ID, &[]))] {
                denies(slots, &[(NOTICES, notices)]);
            }
            denies(slots, &[("tmp-notices", &noted)]);
            denies(slots, &[(LOCK, b"pid 7")]);
            let committed = Frontier {
                revision: Revision(1),
                ..record
            };
            denies(slots, &[(FRONTIER[0], &committed.encode())]);
            denies(slots, &[(LOG, &longer(&header(ID)))]);
            let files = [
                LOG,
                FRONTIER[0],
                FRONTIER[1],
                NOTICES,
                "tmp-notices",
                "tmp-boot",
            ];
            for name in files {
                let dir = cut(slots);
                let _ = fs::remove_file(dir.join(name));
                fs::create_dir(dir.join(name)).unwrap();
                is_corrupt(&dir, name);
            }
            let dir = cut(slots);
            fs::remove_file(dir.join(LOCK)).unwrap();
            fs::create_dir(dir.join(LOCK)).unwrap();
            is_corrupt(&dir, "LOCK directory");
            #[cfg(unix)]
            {
                // The link leads to an empty file, as a `LOCK` is.
                let dir = cut(slots);
                let empty = dir.with_extension("empty");
                fs::write(&empty, "").unwrap();
                fs::remove_file(dir.join(LOCK)).unwrap();
                std::os::unix::fs::symlink(&empty, dir.join(LOCK)).unwrap();
                is_corrupt(&dir, "LOCK link");
            }
        }

        // A record at another revision, in a complete store too.
        let committed = Frontier {
            revision: Revision(1),
            ..record
        };
        denies(2, &[(FRONTIER[0], &committed.encode())]);

        // Each wrong field of a record beside the one slot.
        for wrong in [
            Boot {
                generation: 1,
                ..slot
            },
            Boot {
                database_id: other,
                ..slot
            },
        ] {
            denies(1, &[(BOOT[0], &wrong.encode())]);
        }
        denies(1, &[(BOOT[0], &longer(&slot.encode()))]);
        for wrong in [
            Frontier {
                database_id: other,
                ..record
            },
            Frontier {
                sequence: 1,
                ..record
            },
            Frontier {
                log_end: HEADER_END + 1,
                ..record
            },
            Frontier {
                frame_digest: [9; 32],
                ..record
            },
        ] {
            denies(1, &[(FRONTIER[0], &wrong.encode())]);
        }
        denies(1, &[(FRONTIER[0], &longer(&record.encode()))]);
        denies(1, &[(FRONTIER[1], &record.encode())]);
        // Records that match a header of another database.
        let theirs = |sequence| {
            let frame_digest = digest(other);
            Frontier {
                sequence,
                frame_digest,
                ..record
            }
            .encode()
        };
        denies(
            1,
            &[
                (LOG, &header(other)),
                (FRONTIER[0], &theirs(0)),
                (FRONTIER[1], &theirs(1)),
            ],
        );
        denies(1, &[(NOTICES, &notice::encode(other, &[]))]);

        // One magic alone marks a directory with a foreign name as a store.
        for (name, magic) in [
            (BOOT[0], "BNDSBOOT"),
            (BOOT[1], "BNDSBOOT"),
            ("checkpoint-0000000000000001", "BNDSCKPT"),
        ] {
            let dir = temp.0.join(format!("{name}-only"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(LOCK), "").unwrap();
            fs::write(dir.join("notes.txt"), "keep").unwrap();
            fs::write(dir.join(name), magic).unwrap();
            is_corrupt(&dir, magic);
        }
    }
}
