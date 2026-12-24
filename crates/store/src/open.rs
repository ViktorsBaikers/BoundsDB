use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs::TryLockError;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;

use boundsdb_types::{DatabaseId, Digest, Error, ErrorCode, Revision, limits};
use boundsdb_wal::{
    FRAME_HEADER_BYTES, FRAME_MAGIC, FRONTIER_BYTES, FrameHeader, Frontier, LOG_HEADER_BYTES,
    LogHeader, MIN_FRAME_BYTES, classify, frame::open_frame,
};

use crate::boot::{self, BOOT_BYTES, Boot};
use crate::checkpoint::{self, TMP_CHECKPOINT};
use crate::commit::Writer;
use crate::judge::judge;
use crate::notice::{self, MAX_NOTICES_BYTES};
use crate::replay::{Mark, Replay};
use crate::settled::{self, Lines, PLACE};
use crate::vfs::{Guard, Held, OPEN_MOVED, keep_owner_and_mode};
use crate::{Notice, NoticeKind, Root, Vfs, VfsFile};

pub(crate) const LOCK: &str = "LOCK";
pub(crate) const BOOT: [&str; 2] = ["boot-0", "boot-1"];
pub(crate) const FRONTIER: [&str; 2] = ["frontier-0", "frontier-1"];
pub(crate) const LOG: &str = "log-00000001";
pub(crate) const NOTICES: &str = "notices";
pub(crate) const REQUIRED: [&str; 6] = [LOCK, BOOT[0], BOOT[1], FRONTIER[0], FRONTIER[1], LOG];
pub(crate) const TMP_BOOT: &str = "tmp-boot";
pub(crate) const TMP_NOTICES: &str = "tmp-notices";
pub(crate) const TMP_FRONTIER: &str = "tmp-frontier";
pub(crate) const TMP_LOG: &str = "tmp-log";
pub(crate) const TMP_DATA: &str = "tmp-data";
pub(crate) const TMP_BACKUP: &str = "tmp-backup";
pub(crate) const SETTLED_FILES: &str = "settled-files";
pub(crate) const LOG_PREFIX: &str = "log-";
pub(crate) const DATA_PREFIX: &str = "data-";
const TEMPORARY: [&str; 7] = [
    TMP_BOOT,
    TMP_NOTICES,
    TMP_CHECKPOINT,
    TMP_FRONTIER,
    TMP_LOG,
    TMP_DATA,
    TMP_BACKUP,
];
pub(crate) const HEADER_END: u64 = LOG_HEADER_BYTES as u64;

pub(crate) type Lock = Arc<dyn VfsFile>;

/// What an init or open found in the store.
pub(crate) struct Opened {
    pub database_id: DatabaseId,
    pub root: Root,
    pub writer: Writer,
    /// What this open found.
    pub found: Vec<Notice>,
    /// Every stored notice, oldest first, `found` included.
    pub stored: Vec<Notice>,
}

pub(crate) fn io_error(what: impl Display, error: io::Error) -> Error {
    Error::new(ErrorCode::IoError, format!("cannot {what}: {error}"))
}

pub(crate) fn corrupt(file: &str, what: impl Display) -> Error {
    Error::new(ErrorCode::Corrupt, format!("{file}: {what}")).with("file", file)
}

pub(crate) fn corrupt_at(file: &str, offset: u64, what: impl Display) -> Error {
    corrupt(file, format!("{what} at offset {offset}")).with("offset", offset)
}

pub(crate) fn take(lock: &dyn VfsFile, dir: &Path) -> Result<(), Error> {
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => {
            let mut message = format!("{} is open in another process or handle", dir.display());
            // A hard-link copy shares `LOCK`, so the holder can be at another path.
            if lock.identity().is_ok_and(|found| found.linked) {
                message += "; `LOCK` has a second link, so a hard-link copy of the database can \
                            be the one that is open";
            }
            Error::new(ErrorCode::DbBusy, message)
        }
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

fn absent_or_damaged(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::InvalidData | ErrorKind::UnexpectedEof
    )
}

pub(crate) fn unreadable(dir: &Path, name: &str, error: io::Error) -> Error {
    io_error(format!("read {}", dir.join(name).display()), error).with("file", name)
}

/// `None` for a missing or damaged file.
pub(crate) fn probe(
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

pub(crate) fn boot_slot(bytes: &[u8], length: u64, index: usize) -> Option<Boot> {
    Boot::decode(bytes)
        .filter(|slot| length == BOOT_BYTES as u64 && slot.generation % 2 == index as u64)
}

pub(crate) fn names_checkpoint(slot: &Boot) -> bool {
    (slot.checkpoint_revision, slot.checkpoint_length) != (Revision(0), 0)
        || slot.checkpoint_digest != [0; 32]
}

pub(crate) fn frontier_record(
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

pub(crate) fn header_digest(header: &[u8], database_id: DatabaseId) -> Option<Digest> {
    LogHeader::decode(header)
        .filter(|(header, _)| header.database_id == database_id)
        .map(|(_, digest)| digest)
}

/// Syncs one file of the store.
pub(crate) fn sync(file: &dyn VfsFile, path: &Path) -> Result<(), Error> {
    file.sync()
        .map_err(|error| write_error(format!("sync {}", path.display()), error))
}

pub(crate) fn sync_dir(vfs: &dyn Vfs, dir: &Path) -> Result<(), Error> {
    vfs.sync_dir(dir)
        .map_err(|error| write_error(format!("sync the directory {}", dir.display()), error))
}

/// Saves where the database stands: every entry of its file system and of those
/// that `syncfs` reaches, then the entry of `dir` in `parent`, which may lie on
/// another one.
pub(crate) fn sync_parent(vfs: &dyn Vfs, dir: &Path, parent: &Path) -> Result<(), Error> {
    let failed = |error| {
        let what = format!("sync the file system of {}", dir.display());
        let mut error = write_error(what, error);
        error.message += "; the file system may have to be mounted again before trying again";
        error
    };
    let handle = vfs
        .open_dir(dir)
        .map_err(|error| io_error(format!("open the directory {}", dir.display()), error))?;
    // It can report once the old failure of another program's file.
    handle
        .save_all()
        .or_else(|_| handle.save_all())
        .map_err(failed)?;
    match vfs.sync_dir(parent) {
        // Some file systems have no directory sync, and a parent that cannot
        // be read cannot be synced; the sync above has saved what it reaches.
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::InvalidInput | ErrorKind::PermissionDenied
            ) =>
        {
            let holds = format!("the directory {} that holds the database", parent.display());
            Err(write_error(format!("sync {holds}"), error))
        }
        _ => Ok(()),
    }
}

/// The `LOCK` file, held once opened, with its directory, its length and the
/// names beside it. The length is `None` without a `LOCK`, and nonzero for one
/// that is not a file.
type Locked = (Option<Held>, Option<u64>, Vec<OsString>);

/// `None` when `LOCK` changed under the opener: the held file is no longer the
/// one named, or a `LOCK` that was not found is listed.
fn lock_and_list(vfs: &dyn Vfs, dir: &Path) -> Result<Option<Locked>, Error> {
    let at_lock = |error| io_error(format!("open LOCK in {}", dir.display()), error);
    let (held, lock_length) = match vfs.open(&dir.join(LOCK)) {
        Ok(lock) => {
            take(&*lock, dir)?;
            let Some(held) = Held::new(vfs, lock.into(), dir, OPEN_MOVED)? else {
                return Ok(None);
            };
            // The directory may have been moved by hand since `LOCK` was opened.
            let there = held.is_there();
            if !there.map_err(|error| Error::new(ErrorCode::IoError, error.to_string()))? {
                return Ok(None);
            }
            let length = held.lock.length().map_err(at_lock)?;
            (Some(held), Some(length))
        }
        Err(error) => match error.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory => (None, None),
            ErrorKind::InvalidData => (None, Some(u64::MAX)),
            _ => return Err(at_lock(error)),
        },
    };
    let guard = held.clone().map(|held| Guard { vfs, held });
    let vfs = guard.as_ref().map_or(vfs, |guard| guard as &dyn Vfs);
    let names = vfs.list(dir).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => foreign(dir),
        _ => io_error(format!("list {}", dir.display()), error),
    })?;
    // An init that ran between those two calls left a `LOCK` to take.
    if lock_length.is_none() && names.iter().any(|name| name == LOCK) {
        return Ok(None);
    }
    Ok(Some((held, lock_length, names)))
}

/// Open steps 1 to 10. Every refusal comes before the first write. A store that
/// is returned survives a power loss, within the limits of the Durability
/// section of the `boundsdb` crate.
pub(crate) fn open(vfs: &dyn Vfs, path: &Path, max_bytes: u64) -> Result<(Held, Opened), Error> {
    let dir = vfs.resolve(path).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => foreign(path),
        _ => io_error(format!("resolve {}", path.display()), error),
    })?;
    // Both causes share one restart.
    let locked = match lock_and_list(vfs, &dir)? {
        None => lock_and_list(vfs, &dir)?,
        locked => locked,
    };
    let Some((held, lock_length, names)) = locked else {
        let message = format!("LOCK in {} changed while it was opened", dir.display());
        return Err(Error::new(ErrorCode::DbBusy, message));
    };
    let guard = held.clone().map(|held| Guard { vfs, held });
    let vfs = guard.as_ref().map_or(vfs, |guard| guard as &dyn Vfs);
    for name in BOOT {
        if let Some((bytes, _)) = probe(vfs, &dir, name, BOOT_BYTES)? {
            boot::check_format(&bytes, name)?;
        }
    }
    let missing = REQUIRED
        .into_iter()
        .find(|required| !names.iter().any(|name| name == required));
    match held {
        Some(held) if missing.is_none() => {
            if lock_length != Some(0) {
                return Err(corrupt(LOCK, "is not empty"));
            }
            let old = settled::read(vfs, &dir);
            // Taken before the first read of what they describe, the place last.
            let mut stored: Vec<&str> = names
                .iter()
                .filter_map(|name| name.to_str())
                .filter(|name| is_store_file(name))
                .collect();
            stored.push(PLACE);
            let now = settled::now(vfs, &dir, &*held.lock, &stored);
            let (mut opened, repair) = verify(vfs, &dir, max_bytes)?;
            let in_place = recover(vfs, &dir, &*held.lock, &names, repair, &old, &now)?;
            opened.writer.in_place = in_place;
            Ok((held, opened))
        }
        _ => Err(
            judge(vfs, &dir, &names, lock_length, missing.unwrap_or(LOCK))
                .unwrap_or_else(|unreadable| unreadable),
        ),
    }
}

pub(crate) fn foreign(dir: &Path) -> Error {
    let message = format!("{} is not a BoundsDB database", dir.display());
    Error::new(ErrorCode::NotADatabase, message)
}

pub(crate) fn is_checkpoint_name(name: &str) -> bool {
    checkpoint_generation(name).is_some()
}

/// The files that a line of the note can name, beside `LOCK`.
fn is_store_file(name: &str) -> bool {
    REQUIRED.contains(&name) || name == NOTICES || is_checkpoint_name(name)
}

fn checkpoint_generation(name: &str) -> Option<u64> {
    hex16(name.strip_prefix(checkpoint::PREFIX)?)
}

fn hex16(digits: &str) -> Option<u64> {
    let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if digits.len() != 16 || !digits.bytes().all(hex) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// Whether `name` is that of a data file.
pub(crate) fn is_data_name(name: &str) -> bool {
    name.strip_prefix(DATA_PREFIX).and_then(hex16).is_some()
}

/// Whether `name` is that of a log segment.
pub(crate) fn is_segment_name(name: &str) -> bool {
    let digits = name.strip_prefix(LOG_PREFIX);
    digits.is_some_and(|digits| digits.len() == 8 && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// What open steps 7 to 10 write.
pub(crate) struct Repair {
    /// The `notices` file as it is to be.
    notices: Vec<u8>,
    /// Whether this open found something to report.
    noticed: bool,
    /// Whether bytes follow the last accepted frame.
    tail: bool,
    /// The offset and bytes of the frame opened beyond the newest record.
    frame: Option<(u64, Vec<u8>)>,
    /// The record of the opened frame, or else the newest readable one.
    record: Frontier,
    /// Both frontier records as read.
    records: [Option<Frontier>; 2],
    /// Both boot slots, the newest first.
    boots: [Boot; 2],
    /// Whether the newest slot still has the 1.0 form in a 1.1 store.
    upgrade: bool,
}

pub(crate) fn remove_if_there(vfs: &dyn Vfs, path: &Path) -> io::Result<()> {
    match vfs.remove(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Whether a write failed for want of space: of the disk, of a quota or of a
/// file-size limit.
fn no_space(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge
    )
}

/// What a refusal for want of space asks for, and nothing for another one.
pub(crate) fn space_advice(error: &io::Error) -> &'static str {
    match no_space(error) {
        true => "; free space or raise the file-size limit",
        false => "",
    }
}

/// `io_error` with what a refusal for want of space asks for.
pub(crate) fn write_error(what: String, error: io::Error) -> Error {
    let advice = space_advice(&error);
    let mut refused = io_error(what, error);
    refused.message += advice;
    refused
}

/// Replaces `name` by a new file that `write` fills and `check` accepts: synced,
/// renamed over it and the directory synced. On a full disk `name` is as it was,
/// the partial file is removed and the cause is returned.
fn publish(
    vfs: &dyn Vfs,
    dir: &Path,
    temporary: &str,
    name: &str,
    write: impl FnOnce(&dyn VfsFile) -> io::Result<()>,
    check: impl FnOnce(&dyn VfsFile) -> Result<(), Error>,
) -> Result<Option<io::Error>, Error> {
    let from = dir.join(temporary);
    let to = dir.join(name);
    // Removed, not truncated: a link left here must not redirect the write.
    let written = remove_if_there(vfs, &from)
        .and_then(|()| vfs.create_private(&from))
        .and_then(|file| {
            // Before the sync, which then saves these too.
            keep_owner_and_mode(vfs, &*file, &to)
                // A lost `notices` file has no mode to keep: the log's will do.
                .or_else(|error| match error.kind() {
                    ErrorKind::NotFound | ErrorKind::InvalidData => {
                        keep_owner_and_mode(vfs, &*file, &dir.join(LOG))
                    }
                    _ => Err(error),
                })?;
            write(&*file)?;
            Ok(file)
        });
    let failed = match written {
        Ok(file) => {
            check(&*file)?;
            match file.sync() {
                Ok(()) => {
                    drop(file);
                    vfs.rename(&from, &to).err().map(|error| ("replace", error))
                }
                Err(error) => Some(("sync", error)),
            }
        }
        Err(error) => Some(("replace", error)),
    };
    match failed {
        None => sync_dir(vfs, dir).map(|()| None),
        Some((_, error)) if no_space(&error) => {
            remove_if_there(vfs, &from)
                .map_err(|error| io_error(format!("remove {}", from.display()), error))?;
            Ok(Some(error))
        }
        Some((what, error)) => Err(io_error(format!("{what} {}", to.display()), error)),
    }
}

/// Replaces `name` with a durable copy of `bytes`.
pub(crate) fn replace(
    vfs: &dyn Vfs,
    dir: &Path,
    temporary: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(), Error> {
    let write = |file: &dyn VfsFile| file.write_at(bytes, 0);
    match publish(vfs, dir, temporary, name, write, |_| Ok(()))? {
        None => Ok(()),
        Some(error) => {
            let what = format!("replace {}", dir.join(name).display());
            Err(write_error(what, error))
        }
    }
}

/// Writes the first `length` bytes of the file `name`, in pieces, and then
/// `more` into `to`.
fn copy(vfs: &dyn Vfs, path: &Path, to: &dyn VfsFile, length: u64, more: &[u8]) -> io::Result<()> {
    let from = vfs.open(path)?;
    let mut piece = vec![0; length.min(checkpoint::PIECE as u64) as usize];
    let mut at = 0;
    while at < length {
        let size = (length - at).min(piece.len() as u64) as usize;
        from.read_at(&mut piece[..size], at)?;
        to.write_at(&piece[..size], at)?;
        at += size as u64;
    }
    to.write_at(more, length)
}

/// A copy that reads otherwise than a moment before. Its source can be whole, so
/// the next open judges it.
fn changed(dir: &Path, name: &str) -> Error {
    let message = format!(
        "{}: changed while this open was saving it; open the database again",
        dir.join(name).display()
    );
    Error::new(ErrorCode::IoError, message).with("file", name)
}

/// Reads a copy of the log frame by frame: its chain has to lead from the header
/// to the end that `verify` found, which `record` holds. A page that was lost
/// can be dropped between two reads.
fn check_log(file: &dyn VfsFile, dir: &Path, record: &Frontier) -> Result<(), Error> {
    let unread = |error| unreadable(dir, TMP_LOG, error);
    let read = |offset, length: u64| {
        let mut bytes = vec![0; length as usize];
        file.read_at(&mut bytes, offset).map_err(unread)?;
        Ok::<_, Error>(bytes)
    };
    let changed = || changed(dir, LOG);
    if file.length().map_err(unread)? != record.log_end {
        return Err(changed());
    }
    let mut digest =
        header_digest(&read(0, HEADER_END)?, record.database_id).ok_or_else(changed)?;
    let mut at = HEADER_END;
    while at < record.log_end {
        let left = record.log_end - at;
        let head = read(at, left.min(FRAME_HEADER_BYTES as u64))?;
        let length = FrameHeader::decode(&head)
            .map(|header| header.frame_length())
            .filter(|&length| length <= left)
            .ok_or_else(changed)?;
        let bytes = read(at, length)?;
        digest = open_frame(&bytes)
            .filter(|(header, ..)| header.previous_digest == digest)
            .map(|(.., digest)| digest)
            .ok_or_else(changed)?;
        at += length;
    }
    if digest != record.frame_digest {
        return Err(changed());
    }
    Ok(())
}

/// The sync of a file that a full disk leaves where it is.
fn sync_in_place(vfs: &dyn Vfs, dir: &Path, name: &str) -> Result<(), Error> {
    let path = dir.join(name);
    let file = vfs
        .open(&path)
        .map_err(|error| unreadable(dir, name, error))?;
    sync(&*file, &path)
}

/// Open steps 7 to 10 (DEC-020 rules 4 to 6). Makes durable what the note does
/// not vouch for, in new files: after a failed sync a page can look clean though
/// it never reached the disk, and writing it again in place does not help
/// either. Returns whether a full disk made it handle a file in place.
fn recover(
    vfs: &dyn Vfs,
    dir: &Path,
    lock: &dyn VfsFile,
    listed: &[OsString],
    repair: Repair,
    old: &Lines,
    now: &Lines,
) -> Result<bool, Error> {
    let Repair {
        notices,
        noticed,
        tail,
        frame,
        record,
        records,
        mut boots,
        upgrade,
    } = repair;
    // One durable 1.1 slot exists before this handle writes anything else.
    boots[0].history |= upgrade;
    let matches = |name: &str| now.get(name).is_some_and(|is| old.get(name) == Some(is));
    let slot = (record.sequence % 2) as usize;
    let newest = (boots[0].generation % 2) as usize;
    let named: Vec<(String, &Boot)> = boots
        .iter()
        .filter(|slot| names_checkpoint(slot))
        .map(|slot| (checkpoint::name(slot.generation), slot))
        .collect();
    // The place last: see `settled::now`.
    let names: Vec<&str> = [LOCK, LOG, NOTICES]
        .into_iter()
        .chain(FRONTIER)
        .chain(BOOT)
        .chain(named.iter().map(|(name, _)| name.as_str()))
        .chain([PLACE])
        .collect();
    let unused = |name: &str| {
        TEMPORARY.contains(&name)
            || is_data_name(name)
            || (is_checkpoint_name(name) && !named.iter().any(|(kept, _)| kept == name))
    };
    let listed = || listed.iter().filter_map(|name| name.to_str());
    // A leftover is removed, so it keeps a store from being settled.
    let settled = !noticed && !tail && !upgrade && frame.is_none() && !listed().any(unused);
    if settled && names.iter().all(|name| matches(name)) {
        return Ok(false);
    }
    // Nothing reads these, and no boot slot names such a checkpoint. On a full
    // disk they can hold the space that the writes below need.
    for name in listed() {
        let above = checkpoint_generation(name).is_some_and(|g| g > boots[0].generation);
        if TEMPORARY.contains(&name) || above {
            let _ = vfs.remove(&dir.join(name));
        }
    }
    let mut wrote = BTreeSet::from([PLACE, FRONTIER[slot], BOOT[newest]]);
    // Files that a full disk left where they are; they get no line.
    let mut left = BTreeSet::new();
    let log_copy = tail || frame.is_some() || !matches(LOG);
    let notices_copy = noticed || !matches(NOTICES);
    // With the line of `LOCK` the store was settled here once, and only this
    // program has changed it since: a full disk then does not stop the open.
    // Hard-link copies share `LOCK`, so no file written in place may have a link.
    let alone = |name: &str| {
        let found = vfs.open(&dir.join(name)).and_then(|file| file.identity());
        found.is_ok_and(|found| !found.linked)
    };
    let checkpoint_names = named.iter().map(|(name, _)| name.as_str());
    let known = matches(LOCK) && [LOG].into_iter().chain(checkpoint_names).all(alone);
    // Beside a damaged record the opened frame can be acknowledged: it is neither
    // cut nor written over itself, which would save nothing.
    let damaged = records.iter().any(Option::is_none);
    // The largest file that this open has to write and cannot handle in place.
    let checkpoints = named
        .iter()
        .filter(|(name, _)| !known && !matches(name))
        .map(|(_, slot)| slot.checkpoint_length);
    let needed = checkpoints
        .chain((log_copy && (!known || damaged)).then_some(record.log_end))
        .chain(notices_copy.then_some(notices.len() as u64))
        .fold(BOOT_BYTES.max(FRONTIER_BYTES) as u64, u64::max);
    let full = |name: &str, cause: io::Error, needed: u64| {
        let message = format!(
            "cannot save {} again: {cause}; free space or raise the file-size limit until a few \
             blocks more than {needed} bytes can be written, then open the database again",
            dir.join(name).display()
        );
        Error::new(ErrorCode::IoError, message).with("file", name)
    };
    // A small file has no in-place path: the ones written last need a block too.
    let save = |temporary: &str, name: &str, bytes: &[u8]| {
        let write = |file: &dyn VfsFile| file.write_at(bytes, 0);
        match publish(vfs, dir, temporary, name, write, |_| Ok(()))? {
            None => Ok(()),
            Some(cause) => Err(full(name, cause, needed)),
        }
    };
    let mut in_place = |name: &str, cause: io::Error| {
        if !known {
            return Err(full(name, cause, needed));
        }
        left.insert(name.to_owned());
        Ok(())
    };

    // Stored before the tail is cut, after which it could not be found again.
    if notices_copy {
        save(TMP_NOTICES, NOTICES, &notices)?;
        wrote.insert(NOTICES);
    }
    if log_copy {
        // Where the frame goes that was opened beyond the newest record.
        let (accepted, bytes) = match &frame {
            Some((at, bytes)) => (*at, &bytes[..]),
            None => (record.log_end, &[][..]),
        };
        let log = dir.join(LOG);
        let write = |file: &dyn VfsFile| copy(vfs, &log, file, accepted, bytes);
        let check = |file: &dyn VfsFile| check_log(file, dir, &record);
        match publish(vfs, dir, TMP_LOG, LOG, write, check)? {
            None => {
                wrote.insert(LOG);
            }
            Some(cause) => {
                if damaged {
                    return Err(full(LOG, cause, needed));
                }
                in_place(LOG, cause)?;
                let written = vfs.open(&log).and_then(|file| {
                    // A trial: a full disk refuses before the cut, which stays (F2).
                    file.write_at(bytes, accepted)?;
                    file.truncate(accepted)?;
                    file.write_at(bytes, accepted)?;
                    Ok(file)
                });
                let synced = written
                    .map_err(|error| ("write", error))
                    .and_then(|file| file.sync().map_err(|error| ("sync", error)));
                synced.map_err(|(what, error)| match no_space(&error) {
                    // The frame goes where one was, so the whole log is what needs room.
                    true => full(LOG, error, needed.max(record.log_end)),
                    false => io_error(format!("{what} {}", log.display()), error),
                })?;
            }
        }
    }
    for (name, slot) in &named {
        if matches(name) {
            continue;
        }
        let path = dir.join(name);
        let write = |file: &dyn VfsFile| copy(vfs, &path, file, slot.checkpoint_length, &[]);
        let check = |_: &dyn VfsFile| {
            let copied = checkpoint::load(vfs, dir, TMP_CHECKPOINT, slot, false);
            copied.map(drop).map_err(|error| match error.code {
                ErrorCode::Corrupt => changed(dir, name),
                _ => error,
            })
        };
        match publish(vfs, dir, TMP_CHECKPOINT, name, write, check)? {
            None => {
                wrote.insert(name);
            }
            Some(cause) => {
                in_place(name, cause)?;
                sync_in_place(vfs, dir, name)?;
            }
        }
    }
    // The boot slot and the frontier slot that are not written below, from what
    // was verified.
    let older = (BOOT[1 - newest], TMP_BOOT, Some(boots[1].encode().to_vec()));
    let other = (
        FRONTIER[1 - slot],
        TMP_FRONTIER,
        records[1 - slot].map(|record| record.encode().to_vec()),
    );
    for (name, temporary, bytes) in [older, other] {
        let Some(bytes) = bytes.filter(|_| !matches(name)) else {
            continue;
        };
        save(temporary, name, &bytes)?;
        wrote.insert(name);
    }
    save(TMP_FRONTIER, FRONTIER[slot], &record.encode())?;
    if !matches(PLACE) {
        // Only the root directory has no parent, and it is its own.
        sync_parent(vfs, dir, dir.parent().unwrap_or(dir))?;
    }
    // Its directory sync also shows that the file system still takes metadata
    // (ASM-004), which the sync of the place alone can report although it lost.
    save(TMP_BOOT, BOOT[newest], &boots[0].encode())?;

    // Only now is it sure which checkpoints the boot slots name.
    let found = vfs
        .list(dir)
        .map_err(|error| io_error(format!("list {}", dir.display()), error))?;
    for name in found.iter().filter_map(|name| name.to_str()) {
        if unused(name) {
            let path = dir.join(name);
            remove_if_there(vfs, &path)
                .map_err(|error| io_error(format!("remove {}", path.display()), error))?;
        }
    }
    let kept: Vec<&str> = names
        .iter()
        .copied()
        .filter(|&name| matches(name) && !wrote.contains(name) && !left.contains(name))
        .collect();
    let renew: Vec<&str> = names
        .into_iter()
        .filter(|&name| !kept.contains(&name) && !left.contains(name))
        .collect();
    let retain = |name: &str| kept.contains(&name);
    // Without the note the next open only does more.
    let _ = settled::write(vfs, dir, Some(lock), &renew, retain, true);
    Ok(!left.is_empty())
}

/// Open steps 2 to 6. No file is changed.
pub(crate) fn verify(vfs: &dyn Vfs, dir: &Path, max_bytes: u64) -> Result<(Opened, Repair), Error> {
    let slot = |index: usize| {
        let name = BOOT[index];
        let (bytes, length) = load(vfs, dir, name, BOOT_BYTES)?;
        boot_slot(&bytes, length, index).ok_or_else(|| corrupt(name, "is damaged"))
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
    let boots = if first.generation > second.generation {
        [first, second]
    } else {
        [second, first]
    };
    // Far past any store lifetime; the next generation must not overflow.
    if boots[0].generation > u64::MAX / 2 {
        return Err(corrupt("boot", "a generation is out of range"));
    }

    // One slot of each version is a stopped activation; the higher one holds.
    let history = boots.iter().any(|slot| slot.history);
    let record = |index: usize| {
        let (bytes, length) = load(vfs, dir, FRONTIER[index], FRONTIER_BYTES)?;
        let record = frontier_record(&bytes, length, index, database_id);
        // Only a 1.1 store names a segment.
        Ok::<_, Error>(record.filter(|record| record.log_segment <= u64::from(history)))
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
    let read = |offset: u64, length: usize| {
        let mut bytes = vec![0; length];
        log.read_at(&mut bytes, offset).map_err(at_log)?;
        Ok::<_, Error>(bytes)
    };
    let header = read(0, log_bytes.min(HEADER_END) as usize)?;
    let digest =
        header_digest(&header, database_id).ok_or_else(|| corrupt_at(LOG, 0, "damaged header"))?;
    if log_bytes < newest.log_end {
        return Err(corrupt_at(LOG, log_bytes, "the log is short"));
    }

    // The newest named checkpoint is loaded; the other one is verified.
    let mark = |record: &Frontier| Mark {
        revision: record.revision,
        log_end: record.log_end,
        digest: record.frame_digest,
    };
    let mut wanted: Vec<Mark> = records.iter().flatten().map(mark).collect();
    let mut loaded = None;
    let named: Vec<(String, &Boot)> = boots
        .iter()
        .filter(|slot| names_checkpoint(slot))
        .map(|slot| (checkpoint::name(slot.generation), slot))
        .collect();
    for (name, slot) in &named {
        let (at, state) = checkpoint::load(vfs, dir, name, slot, loaded.is_none())?;
        match state {
            Some((root, identities)) => loaded = Some((at, root, identities)),
            None => wanted.push(at),
        }
    }
    let checkpoint_end = loaded.as_ref().map_or(HEADER_END, |(at, ..)| at.log_end);

    let mut replay = Replay::new(digest, loaded, wanted, max_bytes);
    replay.history = history;
    // Each checkpoint is compared once the log has given its revision.
    let compare = |replay: &Replay| {
        for (name, slot) in &named {
            if slot.checkpoint_revision == replay.at.revision {
                let (root, identities) = (&replay.root, &replay.identities);
                checkpoint::compare(vfs, dir, name, slot, root, identities)?;
            }
        }
        Ok::<_, Error>(())
    };
    while replay.at.log_end < newest.log_end {
        let offset = replay.at.log_end;
        let fail = |what: &str| corrupt_at(LOG, offset, what);
        if newest.log_end - offset < MIN_FRAME_BYTES {
            return Err(fail("a frame is cut short"));
        }
        let head = read(offset, FRAME_HEADER_BYTES)?;
        let header = FrameHeader::decode(&head).ok_or_else(|| fail("a damaged frame header"))?;
        if header.frame_length() > newest.log_end - offset {
            return Err(fail("a frame passes the frontier"));
        }
        replay.frame(&read(offset, header.frame_length() as usize)?)?;
        compare(&replay)?;
    }
    if replay.at != mark(&newest) {
        return Err(corrupt_at(LOG, HEADER_END, "no frame matches the frontier"));
    }

    // Two frames of any size fit, and two are enough to refuse.
    let max_frame = MIN_FRAME_BYTES + limits::MAX_FRAME_BYTES as u64;
    let rest = (log_bytes - newest.log_end).min(2 * max_frame);
    let mut after = read(newest.log_end, rest as usize)?;
    // A 1.1 frame is never a torn tail of a 1.0 store.
    let version_2 = after.get(8..10) == Some(&2u16.to_le_bytes()[..]);
    if !history && after.starts_with(&FRAME_MAGIC) && version_2 {
        return Err(corrupt_at(
            LOG,
            newest.log_end,
            "a 1.1 frame in a 1.0 store",
        ));
    }
    let next = Revision(newest.revision.0 + 1);
    let found = classify(&after, newest.frame_digest, next);
    if found.frames > 1 {
        return Err(corrupt(
            "frontier",
            "two or more frames follow the newest record",
        ));
    }
    let damaged = records.iter().position(Option::is_none);
    if found.frames == 0
        && let Some(index) = damaged
    {
        return Err(corrupt(FRONTIER[index], "the record is damaged"));
    }
    let mut record = newest;
    let mut frame = None;
    if found.frames == 1 {
        after.truncate(found.length);
        replay.frame(&after)?;
        compare(&replay)?;
        record = Frontier {
            database_id,
            sequence: newest.sequence + 1,
            revision: replay.at.revision,
            log_end: replay.at.log_end,
            log_segment: u64::from(history),
            frame_digest: replay.at.digest,
        };
        frame = Some((newest.log_end, after));
    }
    let (root, identities) = replay.finish()?;

    let (bytes, length) = probe(vfs, dir, NOTICES, MAX_NOTICES_BYTES)?.unwrap_or_default();
    let stored = notice::decode(&bytes, database_id).filter(|_| length == bytes.len() as u64);
    let note = |kind, slot, offset, length| Notice {
        kind,
        slot,
        revision: record.revision,
        offset,
        length,
    };
    let mut found = Vec::new();
    if stored.is_none() {
        found.push(note(NoticeKind::NoticesDamaged, 0, 0, 0));
    }
    if let Some(index) = damaged {
        found.push(note(NoticeKind::FrontierRecordDamaged, index as u32, 0, 0));
    }
    let tail = log_bytes > record.log_end;
    if tail {
        let length = log_bytes - record.log_end;
        found.push(note(NoticeKind::TailDiscarded, 0, record.log_end, length));
    }
    let mut stored = stored.unwrap_or_default();
    // An open that failed after it stored its notices finds some of them again.
    // One open finds at most three, so an identical one among the newest three
    // is not repeated.
    let newest = stored[stored.len().saturating_sub(3)..].to_vec();
    stored.extend(found.iter().filter(|notice| !newest.contains(notice)));
    stored.drain(..stored.len().saturating_sub(notice::MAX_NOTICES));
    let notices = notice::encode(database_id, &stored);

    let mut slots = boots;
    slots[0].history = history;
    if slots[0].generation % 2 != 0 {
        slots.swap(0, 1);
    }
    let writer = Writer {
        history,
        boots: slots,
        log_end: record.log_end,
        checkpoint_end,
        checkpoint_revision: boots
            .iter()
            .find(|slot| names_checkpoint(slot))
            .map_or(Revision(0), |slot| slot.checkpoint_revision),
        generation: boots[0].generation,
        sequence: record.sequence,
        digest: record.frame_digest,
        identities,
        read_only: false,
        uncertain: None,
        wrote: BTreeSet::new(),
        in_place: false,
        cut_back: false,
    };
    let repair = Repair {
        notices,
        noticed: !found.is_empty(),
        tail,
        frame,
        record,
        records,
        boots,
        upgrade: history && !boots[0].history,
    };
    let opened = Opened {
        database_id,
        root,
        writer,
        found,
        stored,
    };
    Ok((opened, repair))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::init::{LOCK_WAIT, init};
    use crate::{Identity, OwnerMode, StdVfs};
    use std::time::{Duration, Instant};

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
        /// A directory whose sync fails, with `unsynced_as` if set.
        unsynced: PathBuf,
        unsynced_as: Option<ErrorKind>,
        /// Runs after the first listing.
        after_list: Mutex<Option<Hook>>,
        directory_renames: AtomicUsize,
        /// Which listing fails, counted from one.
        refused_list: usize,
        lists: AtomicUsize,
        /// Runs after that rename, counted from one.
        after_rename: Mutex<Option<(usize, Hook)>>,
        /// Sets owner and group of a new file in place of `fchown`.
        #[cfg(unix)]
        chown: Option<crate::vfs::Chown>,
    }

    struct Contested {
        file: Box<dyn VfsFile>,
        busy: AtomicUsize,
        moved: Arc<AtomicUsize>,
        fails: bool,
        on_lock: Mutex<Option<Hook>>,
        identity_fails: bool,
        /// Of a directory: its sync fails, with this kind if set.
        unsynced: Option<Option<ErrorKind>>,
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
            match self.unsynced {
                Some(kind) => Err(unsynced(kind)),
                None => self.file.sync(),
            }
        }
        fn truncate(&self, length: u64) -> io::Result<()> {
            self.file.truncate(length)
        }
        fn identity(&self) -> io::Result<Identity> {
            self.file.identity()
        }
        fn save_all(&self) -> io::Result<()> {
            self.file.save_all()
        }
        fn owner_and_mode(&self) -> io::Result<OwnerMode> {
            self.file.owner_and_mode()
        }
        fn keep_owner_and_mode(&self, of: OwnerMode) -> io::Result<()> {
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
        fn contested(&self, file: Box<dyn VfsFile>, on_lock: Option<Hook>) -> Box<Contested> {
            Box::new(Contested {
                file,
                busy: self.busy.into(),
                moved: self.moved.clone(),
                fails: self.lock_fails,
                on_lock: Mutex::new(on_lock),
                identity_fails: self.identity_fails,
                unsynced: None,
                #[cfg(unix)]
                chown: None,
            })
        }
    }

    impl Vfs for Faults {
        fn now(&self) -> std::time::SystemTime {
            StdVfs.now()
        }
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
                let (held, _) = init(&StdVfs, dir, ID, LOCK_WAIT).unwrap();
                *self.held.lock().unwrap() = keep.then_some(held.lock);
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
            StdVfs.rename(from, to)?;
            let mut after = self.after_rename.lock().unwrap();
            let done = self.renames.load(SeqCst);
            if let Some((_, hook)) = after.take_if(|(at, _)| *at == done) {
                hook();
            }
            Ok(())
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            StdVfs.remove(path)
        }
        fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
            if self.lists.fetch_add(1, SeqCst) + 1 == self.refused_list {
                return Err(io::Error::other("injected"));
            }
            let names = StdVfs.list(path);
            if let Some(hook) = self.after_list.lock().unwrap().take() {
                hook();
            }
            names
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            if path == self.unsynced {
                return Err(unsynced(self.unsynced_as));
            }
            StdVfs.sync_dir(path)
        }
        fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            let directory = StdVfs.open_dir(path)?;
            if path != self.unsynced {
                return Ok(directory);
            }
            let mut found = self.contested(directory, None);
            found.unsynced = Some(self.unsynced_as);
            Ok(found)
        }
        fn place(&self, dir: &Path) -> io::Result<Identity> {
            StdVfs.place(dir)
        }
        fn tick(&self) {
            StdVfs.tick()
        }
    }

    const ID: DatabaseId = DatabaseId([1; 16]);

    fn unsynced(kind: Option<ErrorKind>) -> io::Error {
        kind.map_or_else(|| io::Error::other("injected"), Into::into)
    }

    fn open(vfs: &dyn Vfs, path: &Path) -> Result<(Held, Opened), Error> {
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
            let next = "otherwise use a path outside this directory that does not exist yet";
            assert!(error.message.ends_with(next), "{error}");
            open(&StdVfs, &store).unwrap();
        }
    }

    #[test]
    fn a_parent_without_directory_sync_holds_a_store() {
        let temp = Temp::new("einval");
        let failing = |unsynced: &Path, kind| Faults {
            unsynced: unsynced.into(),
            unsynced_as: kind,
            ..Faults::default()
        };
        // Without its note, an open saves the place again.
        let forget = |dir: &Path| fs::remove_file(dir.join("settled")).unwrap();

        // A parent without directory sync, or one that cannot be read.
        for (name, kind) in [
            ("einval", ErrorKind::InvalidInput),
            ("denied", ErrorKind::PermissionDenied),
        ] {
            let dir = temp.0.join(name);
            let accepted = failing(&temp.0, Some(kind));
            init(&accepted, &dir, ID, LOCK_WAIT).unwrap();
            open(&accepted, &dir).unwrap();
        }

        let holds = format!("the directory {} that holds the database", temp.0.display());
        let said = |result: Error| {
            assert_eq!(result.code, ErrorCode::IoError, "{result}");
            let start = format!("cannot sync {holds}");
            assert!(result.message.starts_with(&start), "{result}");
            result.message
        };
        let other = failing(&temp.0, None);
        let dir = temp.0.join("einval");
        forget(&dir);
        let message = said(refused(open(&other, &dir)));
        assert!(!message.contains("copy it again"), "{message}");
        let path = temp.0.join("other");
        let message = said(refused(init(&other, &path, ID, LOCK_WAIT)));
        let next = "; init did not finish; run it again with a path that does not exist yet";
        assert!(message.ends_with(next), "{message}");
        assert!(!message.contains("doctor"), "{message}");

        // The database directory itself has to sync.
        let own = temp.0.join("own");
        let einval = Some(ErrorKind::InvalidInput);
        // The failed open above wrote no note.
        for error in [
            refused(open(&failing(&dir, einval), &dir)),
            refused(init(&failing(&own, einval), &own, ID, LOCK_WAIT)),
        ] {
            assert_eq!(error.code, ErrorCode::IoError, "{error}");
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
            let (held, _) = init(&StdVfs, &path, ID, LOCK_WAIT).unwrap();
            *handle.lock().unwrap() = Some(held.lock);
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
            LOCK,
            LOG,
            FRONTIER[0],
            FRONTIER[1],
            TMP_NOTICES,
            NOTICES,
            TMP_BOOT,
            BOOT[0],
            BOOT[1],
            // macOS and Windows may take this for `notices`.
            "Notices",
        ];
        for (case, made) in writes.into_iter().enumerate() {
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
            // The entry as it was found, in its own case.
            let name = dir.join(made).display().to_string();
            assert!(error.message.contains(&name), "{made}: {error}");
            assert!(error.message.contains("init did not finish"), "{error}");
            let next = "use a path that does not exist yet";
            assert!(error.message.ends_with(next), "{made}: {error}");
            assert!(!error.message.contains("doctor"), "{made}: {error}");
            assert_eq!(fs::read(&file).unwrap(), b"keep", "{made}");
        }

        // A listing before each of the three renames: init made PATH, so each
        // listing comes before one of them.
        for failed in 1..=3 {
            let vfs = Faults {
                refused_list: failed,
                ..Faults::default()
            };
            let dir = temp.0.join(format!("unlisted-{failed}"));
            let error = refused(init(&vfs, &dir, ID, LOCK_WAIT));
            assert_eq!(error.code, ErrorCode::IoError, "{error}");
            assert!(error.message.contains("cannot list"), "{error}");
            assert_eq!(vfs.lists.load(SeqCst), failed);
            assert_eq!(vfs.renames.load(SeqCst), failed - 1);
        }

        // Between two renames: after `boot-0`, something takes the name `boot-1`.
        let dir = temp.0.join("between");
        let file = dir.join(BOOT[1]);
        let path = file.clone();
        let appear: Hook = Box::new(move || fs::write(path, "keep").unwrap());
        let vfs = Faults {
            after_rename: Mutex::new(Some((2, appear))),
            ..Faults::default()
        };
        let error = refused(init(&vfs, &dir, ID, LOCK_WAIT));
        assert_eq!(error.code, ErrorCode::NotEmpty, "{error}");
        assert!(error.message.contains(BOOT[1]), "{error}");
        assert_eq!(fs::read(&file).unwrap(), b"keep");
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
            let next = "; init did not finish; run it again with a path that does not exist yet";
            assert!(error.message.ends_with(next), "{error}");
            assert!(!error.message.contains("doctor"), "{error}");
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
        // No note vouches for a slot yet, so all four were replaced.
        let replaced = before.iter().zip(&after).filter(|(a, b)| a.3 != b.3);
        assert_eq!(replaced.count(), 4);

        // A refused owner: the group, set on its own, is still kept.
        let unowned = chown(|file, uid, gid| match gid {
            None => Err(ErrorKind::PermissionDenied.into()),
            Some(_) => std::os::unix::fs::fchown(file, uid, gid),
        });
        // Without its note, the open replaces every file.
        fs::remove_file(dir.join("settled")).unwrap();
        open(&unowned, &dir).unwrap();
        assert_eq!(kept(files()), kept(before));
        // A temporary file is never open to group and others.
        let found = std::mem::take(&mut *FOUND.lock().unwrap());
        let private = found.iter().all(|mode| mode & 0o077 == 0);
        // The refused slot, then the log, `notices`, four slots and the note.
        assert!(found.len() == 8 && private, "{found:?}");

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
                assert_eq!(modes, [mode; 4]);
                // Owner and group of the four replaced slots, each on its own.
                assert_eq!(CALLS.swap(0, SeqCst), 8);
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
        let of = |path: &Path| {
            let found = fs::metadata(path).unwrap();
            let (uid, gid, mode) = (found.uid(), found.gid(), found.mode());
            OwnerMode { uid, gid, mode }
        };
        let ((own, _), (_, file)) = (make("own", 0o620), make("mine", 0o600));
        // The owner comes last, when the mode is already complete; 0620 is cut before that.
        crate::vfs::keep_owner_and_mode_with(&file, of(&own), record).unwrap();
        let last = std::mem::take(&mut *SEEN.lock().unwrap()).pop();
        assert_eq!(last.unwrap().2 & 0o7777, 0o620);

        let theirs = Path::new("/etc/passwd");
        let (old, mine) = (fs::metadata(theirs).unwrap(), file.metadata().unwrap());
        // A group that cannot be kept gets what others get. This needs another group than
        // ours at `theirs`; with the same one nothing is cut.
        crate::vfs::keep_owner_and_mode_with(&file, of(theirs), |_, _, _| {
            Err(ErrorKind::PermissionDenied.into())
        })
        .unwrap();
        assert_eq!(file.metadata().unwrap().mode(), old.mode());

        if old.uid() == mine.uid() {
            eprintln!("skipped: this user owns {}", theirs.display());
            return;
        }
        crate::vfs::keep_owner_and_mode_with(&file, of(theirs), record).unwrap();
        let seen = SEEN.lock().unwrap();
        let ids: Vec<_> = seen.iter().map(|&(uid, gid, _)| (uid, gid)).collect();
        let gid = (old.gid() != mine.gid()).then_some(old.gid());
        assert_eq!(ids, [(None, gid), (Some(old.uid()), None)]);
    }

    #[test]
    fn a_note_that_appears_while_init_runs_is_not_replaced() {
        let temp = Temp::new("noted");
        let dir = temp.0.join("db");
        let file = dir.join("settled");
        let path = file.clone();
        let appear: Hook = Box::new(move || fs::write(path, "keep").unwrap());
        // After the rename of `boot-1`, the last one of init.
        let vfs = Faults {
            after_rename: Mutex::new(Some((3, appear))),
            ..Faults::default()
        };
        let limits = crate::StoreLimits::default();
        let error = refused(crate::Store::init(Arc::new(vfs), &dir, limits, ID));
        assert_eq!(error.code, ErrorCode::NotEmpty, "{error}");
        let name = file.display().to_string();
        assert!(error.message.contains(&name), "{error}");
        assert_eq!(fs::read(&file).unwrap(), b"keep");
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
            history: false,
        };
        let record = Frontier {
            database_id: ID,
            sequence: 0,
            revision: Revision(0),
            log_end: HEADER_END,
            log_segment: 0,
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
            let with_note = cut(slots);
            fs::write(with_note.join("settled"), "").unwrap();
            is_corrupt(&with_note, "a note");

            for wrong in checkpoints {
                let name = if slots == 0 { "tmp-boot" } else { BOOT[0] };
                denies(slots, &[(name, &wrong.encode())]);
            }
            for name in ["tmp-checkpoint", "checkpoint-0000000000000001", "notes.txt"] {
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
            // A leftover of an open that replaced the newest record (A5 (b)).
            denies(slots, &[(TMP_FRONTIER, &committed.encode())]);
            for bytes in [&record.encode()[..], b""] {
                let dir = cut(slots);
                fs::write(dir.join(TMP_FRONTIER), bytes).unwrap();
                let left = refused(open(&StdVfs, &dir));
                assert_eq!(left.code, ErrorCode::NotADatabase, "{left}");
            }
            denies(slots, &[(LOG, &longer(&header(ID)))]);
            denies(slots, &[(TMP_LOG, &longer(&header(ID)))]);
            let files = [
                LOG,
                FRONTIER[0],
                FRONTIER[1],
                NOTICES,
                "tmp-notices",
                "tmp-boot",
                TMP_FRONTIER,
                TMP_LOG,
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
