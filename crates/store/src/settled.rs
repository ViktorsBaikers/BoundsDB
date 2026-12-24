//! The note `settled`: what was made durable where the store stands (DEC-020).
//! It is local, no part of the format, and only ever saves work: a line counts
//! when it equals what its file is now, so a torn or stale one never matches.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::Path;

use boundsdb_types::Error;

use crate::init::taken;
use crate::open::{BOOT, FRONTIER, LOCK, LOG, NOTICES, remove_if_there};
use crate::vfs::{Identity, keep_owner_and_mode};
use crate::{Vfs, VfsFile};

pub(crate) const SETTLED: &str = "settled";
/// The key of the line of the place.
pub(crate) const PLACE: &str = ".";
/// Holds every line at its longest.
const BYTES: usize = 1024;

/// Each name with the rest of its line.
pub(crate) type Lines = BTreeMap<String, String>;

fn parse(bytes: &[u8]) -> Lines {
    let text = String::from_utf8_lossy(bytes);
    let lines = text.lines().filter_map(|line| line.split_once(' '));
    lines.map(|(name, is)| (name.into(), is.into())).collect()
}

/// The line of `name`. `LOCK` has no length.
fn line(name: &str, found: &Identity) -> String {
    let Identity {
        file,
        length,
        changed: (seconds, nanos),
        linked: _,
    } = found;
    let length = match length {
        Some(length) if name != LOCK => format!(" {length}"),
        _ => String::new(),
    };
    format!("{file}{length} {seconds}.{nanos:09}")
}

/// What `name` is now: a store file, `LOCK` through the handle that holds the
/// lock, or the place. A store file with a second link has no line and matches
/// none: it is saved anew, so that nothing is written to the other name. Nothing
/// makes `LOCK` anew, and a link or its removal changes its change time.
fn identity(
    vfs: &dyn Vfs,
    dir: &Path,
    lock: Option<&dyn VfsFile>,
    name: &str,
) -> io::Result<Identity> {
    match (name, lock) {
        (PLACE, _) => vfs.place(dir),
        (LOCK, Some(lock)) => lock.identity(),
        _ => {
            let found = vfs.open(&dir.join(name))?.identity()?;
            match found.linked && name != LOCK {
                true => Err(io::Error::other("has a second link")),
                false => Ok(found),
            }
        }
    }
}

/// The bytes of a note: a file of `BYTES` bytes that starts with `LOCK ` and has
/// one link. Any other can be a file from outside, hard-linked here, or the note
/// of a hard-link copy: it is never written to and none of its lines counts. What
/// a process leaves that was killed while it made the first note is none either,
/// and is made anew.
fn note(file: &dyn VfsFile) -> io::Result<Option<Vec<u8>>> {
    let length = file.length()?;
    let mut bytes = vec![0; length.min(BYTES as u64) as usize];
    file.read_at(&mut bytes, 0)?;
    let shaped = length == BYTES as u64 && bytes.starts_with(b"LOCK ");
    Ok((shaped && !file.identity()?.linked).then_some(bytes))
}

/// The note as it stands; empty when it cannot be read.
pub(crate) fn read(vfs: &dyn Vfs, dir: &Path) -> Lines {
    let found = vfs.open(&dir.join(SETTLED)).and_then(|file| note(&*file));
    let bytes = found.ok().flatten();
    bytes.map_or_else(Lines::new, |bytes| parse(&bytes))
}

/// The lines that `names` would have now, in the order given. The place has to
/// come last: in an overlay, opening a file first changes the directory.
pub(crate) fn now(vfs: &dyn Vfs, dir: &Path, lock: &dyn VfsFile, names: &[&str]) -> Lines {
    let found = names.iter().filter_map(|&name| {
        let found = identity(vfs, dir, Some(lock), name).ok()?;
        Some((name.to_owned(), line(name, &found)))
    });
    found.collect()
}

/// The note, made anew only when it is missing, a link, no regular file, may not
/// be opened or is no note; and whether it was.
fn open(vfs: &dyn Vfs, dir: &Path) -> io::Result<(Box<dyn VfsFile>, bool)> {
    let path = dir.join(SETTLED);
    match vfs.open(&path) {
        Ok(file) if note(&*file)?.is_some() => Ok((file, false)),
        // Kept after any other error: it says that the store is known here.
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::InvalidData | ErrorKind::PermissionDenied
            ) =>
        {
            Err(error)
        }
        _ => {
            remove_if_there(vfs, &path)?;
            let file = vfs.create_private(&path)?;
            keep_owner_and_mode(vfs, &*file, &dir.join(LOG))?;
            Ok((file, true))
        }
    }
}

/// Writes the note of a store that `init` has just made, last. Both boot slots
/// are saved by then, so only a file that took its name is a failure.
pub(crate) fn first(vfs: &dyn Vfs, lock: &dyn VfsFile, dir: &Path) -> Result<(), Error> {
    let path = dir.join(SETTLED);
    let file = match vfs.create(&path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Err(taken(&path)),
        Err(_) => return Ok(()),
        Ok(file) => file,
    };
    let names = [LOCK, LOG, NOTICES].into_iter().chain(FRONTIER).chain(BOOT);
    // The place last: see `now`.
    let names: Vec<&str> = names.chain([PLACE]).collect();
    // Without the note the next open only does more. The entry is synced, so
    // that the store stays known here for a full disk.
    let _ = fill(vfs, dir, &*file, Some(lock), &names, |_| false)
        .and_then(|()| file.sync())
        .and_then(|()| vfs.sync_dir(dir));
    Ok(())
}

/// Renews the lines of `renew` and keeps those of the old ones that `retain`
/// names. A change in the tick of the clock in which the note is written could
/// repeat unseen, so such a line is left out. With `sync`, a note that was made
/// anew has its entry synced too.
pub(crate) fn write(
    vfs: &dyn Vfs,
    dir: &Path,
    lock: Option<&dyn VfsFile>,
    renew: &[&str],
    retain: impl Fn(&str) -> bool,
    sync: bool,
) -> io::Result<()> {
    let (file, made) = open(vfs, dir)?;
    fill(vfs, dir, &*file, lock, renew, retain)?;
    if sync {
        file.sync()?;
        if made {
            vfs.sync_dir(dir)?;
        }
    }
    Ok(())
}

/// Writes the lines into the open note.
fn fill(
    vfs: &dyn Vfs,
    dir: &Path,
    file: &dyn VfsFile,
    lock: Option<&dyn VfsFile>,
    renew: &[&str],
    retain: impl Fn(&str) -> bool,
) -> io::Result<()> {
    let mut lines = Lines::new();
    for last in [false, true] {
        // The old bytes again: a process that ends here leaves the old note.
        let mut old = vec![0; BYTES];
        let length = file.length()?.min(BYTES as u64) as usize;
        file.read_at(&mut old[..length], 0)?;
        file.write_at(&old, 0)?;
        let written = file.identity()?.changed;
        lines = parse(&old[..length]);
        lines.retain(|name, _| retain(name));
        let mut late = false;
        for &name in renew {
            lines.remove(name);
            match identity(vfs, dir, lock, name) {
                Ok(found) if found.changed < written => {
                    lines.insert(name.into(), line(name, &found));
                }
                Ok(_) => {
                    late = true;
                    // The cut gives `LOCK` the present time, also after a copy
                    // that was made while the clock was ahead.
                    if name == LOCK
                        && !last
                        && let Some(lock) = lock
                    {
                        let _ = lock.truncate(0).and_then(|()| lock.sync());
                    }
                }
                Err(_) => {}
            }
        }
        if !late || last {
            break;
        }
        vfs.tick();
    }
    // `LOCK` first: a file is a note by it, it says that the store is known here,
    // and a torn write does not change it. Left out, it equals no file, and the
    // other lines still count. Then the log.
    let lock = lines.remove(LOCK).unwrap_or_else(|| "-".into());
    let log = lines.remove_entry(LOG);
    let mut text = format!("{LOCK} {lock}\n");
    for (name, is) in log.into_iter().chain(lines) {
        text += &format!("{name} {is}\n");
    }
    let mut bytes = text.into_bytes();
    bytes.resize(BYTES, 0);
    file.write_at(&bytes, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_holds_every_line_at_its_longest() {
        let identity = |file: String, length| Identity {
            file,
            length,
            changed: (i64::MIN, 999_999_999),
            linked: false,
        };
        let file = identity(u64::MAX.to_string(), Some(u64::MAX));
        let checkpoints = [u64::MAX, u64::MAX - 1].map(crate::checkpoint::name);
        let names = [LOG, NOTICES].into_iter().chain(BOOT).chain(FRONTIER);
        let names = names.chain(checkpoints.iter().map(String::as_str));
        let mut bytes: usize = names
            .chain([LOCK])
            .map(|name| format!("{name} {}\n", line(name, &file)).len())
            .sum();
        let place = identity("f".repeat(64), None);
        bytes += format!("{PLACE} {}\n", line(PLACE, &place)).len();
        assert!(bytes <= BYTES, "{bytes}");
    }
}
