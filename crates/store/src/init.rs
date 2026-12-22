//! Creating a store in an absent or empty directory.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use boundsdb_types::{DatabaseId, Error, ErrorCode, Revision, limits};
use boundsdb_wal::{Frontier, LogHeader};

use crate::boot::Boot;
use crate::notice;
use crate::open::{
    BOOT, FRONTIER, HEADER_END, LOCK, LOG, Lock, NOTICES, Opened, TMP_BOOT, TMP_NOTICES, io_error,
    sync_dir, take, verify,
};
use crate::{Vfs, VfsFile};

pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(1);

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
        "{} exists already and init replaces no file, so init did not finish; \
         use a path that does not exist yet",
        path.display()
    );
    Error::new(ErrorCode::NotEmpty, message)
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
    if let Some(found) = names.iter().find(|entry| entry.eq_ignore_ascii_case(name)) {
        return Err(taken(&dir.join(found)));
    }
    vfs.rename(&dir.join(temporary), &dir.join(name))
        .map_err(|error| io_error(format!("rename {temporary} to {name}"), error))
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
            ErrorKind::AlreadyExists => taken(&dir.join(LOCK)),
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
        sync_dir(vfs, dir).inspect_err(|_| {
            // No later sync saves this entry, so a store opened from it could lose
            // the slot in a power loss. Without it init is plainly unfinished.
            let _ = vfs.remove(&dir.join(name));
        })?;
    }
    // Not CORRUPT: a new database has no copy to restore.
    let verified = verify(vfs, dir, limits::MAX_STORE_BYTES).map_err(|mut error| {
        error.code = ErrorCode::IoError;
        error
    });
    Ok(verified?.0)
}
