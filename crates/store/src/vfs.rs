use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use boundsdb_types::Error;

use crate::open::{LOCK, io_error};

/// Every file operation of the store, so that tests can replace the file system.
pub trait Vfs: Send + Sync {
    /// The real absolute path of an existing entry.
    fn resolve(&self, path: &Path) -> io::Result<PathBuf>;
    /// Creates one directory; fails if the name exists.
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Creates a file for reading and writing; fails if the name exists.
    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// `create`, on Unix with mode 0600 until the file takes the mode of the one
    /// that it replaces. Access control lists are not kept, so it can then be
    /// open to other users than that file was, where that file had a list or the
    /// directory has a default one: see [`VfsFile::keep_owner_and_mode`].
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// Opens an existing regular file for reading and writing. Anything else,
    /// a symbolic link included, is `InvalidData`.
    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// Renames a file, replacing what has the new name, in one step.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Removes a file.
    fn remove(&self, path: &Path) -> io::Result<()>;
    /// The names in a directory.
    fn list(&self, path: &Path) -> io::Result<Vec<OsString>>;
    /// Makes the entries of a directory durable.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
    /// Opens a directory, for [`VfsFile::is_at`], [`VfsFile::sync`] and
    /// [`VfsFile::save_all`].
    fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// The identity of a resolved directory and of those above it on its
    /// device. It fails where there is no inode and no change time.
    fn place(&self, dir: &Path) -> io::Result<Identity>;
    /// Waits until the clock of the file system has moved.
    fn tick(&self);
    /// The time of day, which commits and pins record.
    fn now(&self) -> SystemTime;
}

/// What tells a file apart from a copy and from an earlier state of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The inode number; of a place, a digest of its path and inodes.
    pub file: String,
    /// The length in bytes, where it says anything.
    pub length: Option<u64>,
    /// The change time, in seconds and nanoseconds.
    pub changed: (i64, i64),
    /// Whether a second name leads to the file; `false` for a place.
    pub linked: bool,
}

/// The owner, group and mode of a file; all zero where the system has none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnerMode {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// One open file of a [`Vfs`].
pub trait VfsFile: Send + Sync {
    /// Takes the exclusive lock without waiting; dropping the file releases it.
    fn try_lock(&self) -> Result<(), TryLockError>;
    /// Whether `path` still names this file, by device and inode on Unix.
    /// Elsewhere the standard library has no stable identity: always true.
    fn is_at(&self, path: &Path) -> io::Result<bool>;
    /// The length in bytes.
    fn length(&self) -> io::Result<u64>;
    /// Fills the whole buffer or fails.
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
    /// Writes all of `data` at `offset`, in bytes.
    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()>;
    /// Makes the data and length of the file durable.
    fn sync(&self) -> io::Result<()>;
    /// Cuts or extends the file to `length` bytes.
    fn truncate(&self, length: u64) -> io::Result<()>;
    /// Its owner, group and mode, for [`VfsFile::keep_owner_and_mode`] of a file
    /// that replaces it.
    fn owner_and_mode(&self) -> io::Result<OwnerMode>;
    /// Takes the mode of `of`, and its owner and group as far as permitted, so
    /// that replacing that file locks nobody out. The group bits are cut to the
    /// bits for others when the group cannot be kept. Access control lists are
    /// not kept. Where that file has one, its group bits are the mask of the
    /// list, so the group of the new file gets what the mask allows.
    fn keep_owner_and_mode(&self, of: OwnerMode) -> io::Result<()>;
    /// Inode, length, change time and whether there is a second link. It fails
    /// where there is no inode and no change time.
    fn identity(&self) -> io::Result<Identity>;
    /// Makes every file and entry of the file system of this directory
    /// durable; elsewhere than on Linux only its own entries.
    fn save_all(&self) -> io::Result<()>;
}

/// The next step of a refusal for a moved directory, once the database is whole
/// and while init makes it.
pub(crate) const OPEN_MOVED: &str = "if it is open here, close it or end the session; then open it \
    where it is now, or restore a copy if it was removed; look up there the identity of each commit \
    made since the move or removal began, or, in a restored copy, since that copy was made, and run \
    again what is not committed";
pub(crate) const INIT_AGAIN: &str =
    "init did not finish; run it again with a path that does not exist yet";

/// The held `LOCK` and the directory that holds it, open as long as the lock.
#[derive(Clone)]
pub(crate) struct Held {
    pub lock: Arc<dyn VfsFile>,
    directory: Arc<dyn VfsFile>,
    pub dir: PathBuf,
    pub next: &'static str,
}

/// Makes the file that replaces `of` as open to others as `of` was, read from a
/// handle: by path, another database could be there for that moment.
pub(crate) fn keep_owner_and_mode(vfs: &dyn Vfs, file: &dyn VfsFile, of: &Path) -> io::Result<()> {
    file.keep_owner_and_mode(vfs.open(of)?.owner_and_mode()?)
}

/// The refusal for a directory that is not the one that is held.
pub(crate) fn moved(dir: &Path, next: &str) -> io::Error {
    io::Error::other(format!(
        "the directory {}, or a file in it, was moved, replaced or removed while the database was \
         in use; {next}",
        dir.display()
    ))
}

impl Held {
    /// Opens the directory, once `lock` is held; `None` when it is not there.
    pub fn new(
        vfs: &dyn Vfs,
        lock: Arc<dyn VfsFile>,
        dir: &Path,
        next: &'static str,
    ) -> Result<Option<Held>, Error> {
        let directory = match vfs.open_dir(dir) {
            Ok(directory) => directory,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => {
                let what = format!("open the directory {}", dir.display());
                return Err(io_error(what, error));
            }
        };
        Ok(Some(Held {
            lock,
            directory: directory.into(),
            dir: dir.to_owned(),
            next,
        }))
    }

    /// Whether `LOCK` and then the directory are still the ones at the path.
    pub fn is_there(&self) -> io::Result<bool> {
        let lock = self.dir.join(LOCK);
        Ok(answer(&lock, self.lock.is_at(&lock))?
            && answer(&self.dir, self.directory.is_at(&self.dir))?)
    }

    /// Neither error has a kind that a caller takes for missing, damaged or full.
    pub fn ask(&self) -> io::Result<()> {
        self.refuse_unless(self.is_there()?)
    }

    fn refuse_unless(&self, there: bool) -> io::Result<()> {
        match there {
            true => Ok(()),
            false => Err(moved(&self.dir, self.next)),
        }
    }
}

/// A question that fails refuses with its own error.
fn answer(path: &Path, found: io::Result<bool>) -> io::Result<bool> {
    found.map_err(|error| io::Error::other(format!("cannot check {}: {error}", path.display())))
}

/// The only way of an open store to its file system (DEC-020 rule 11). The store
/// works by path, so when somebody moves its directory away and another database
/// takes the path, it would write into that one. Before what changes an entry and
/// after what reads by path, this asks whether the held `LOCK` is still the one
/// in the directory and the directory the one at the path; after the open of a
/// file also whether that file is. What goes through a handle needs no question.
/// `LOCK` alone would not do: a hard-link copy of the database shares it.
pub(crate) struct Guard<T> {
    pub vfs: T,
    pub held: Held,
}

impl<T> Guard<T> {
    /// `result`, also a failure, counts only when the directory is still there.
    fn then<V>(&self, result: io::Result<V>) -> io::Result<V> {
        self.held.ask().and(result)
    }
}

impl<T: Deref + Send + Sync> Vfs for Guard<T>
where
    T::Target: Vfs,
{
    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        self.vfs.resolve(path)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.held.ask()?;
        self.vfs.create_dir(path)
    }
    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        self.held.ask()?;
        self.vfs.create(path)
    }
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        self.held.ask()?;
        self.vfs.create_private(path)
    }
    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        // The file last: asked earlier, it could be the other database's while
        // that one still stands at the path.
        let file = self.then(self.vfs.open(path))?;
        self.held.refuse_unless(answer(path, file.is_at(path))?)?;
        Ok(file)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.held.ask()?;
        self.vfs.rename(from, to)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        self.held.ask()?;
        self.vfs.remove(path)
    }
    fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
        self.then(self.vfs.list(path))
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        // The held directory through its handle: by path, the sync could reach
        // another one and leave a rename here unsaved.
        self.then(match path == self.held.dir {
            true => self.held.directory.sync(),
            false => self.vfs.sync_dir(path),
        })
    }
    fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        self.then(self.vfs.open_dir(path))
    }
    // Only feeds the note.
    fn place(&self, dir: &Path) -> io::Result<Identity> {
        self.vfs.place(dir)
    }
    fn tick(&self) {
        self.vfs.tick()
    }
    fn now(&self) -> SystemTime {
        self.vfs.now()
    }
}

/// The file system of the operating system.
pub struct StdVfs;

/// A file of `StdVfs`. It unlocks as it closes: a child process between fork
/// and exec holds a duplicate of the handle, which would keep the lock.
struct StdFile(File);

impl Drop for StdFile {
    fn drop(&mut self) {
        // Nothing to report for a file that was never locked; closing follows.
        let _ = self.0.unlock();
    }
}

fn wrap(file: File) -> Box<dyn VfsFile> {
    Box::new(StdFile(file))
}

fn read_write() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    options
}

/// A directory, open so that it can be synced.
fn directory(path: &Path) -> io::Result<File> {
    #[cfg(not(windows))]
    return File::open(path);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        read_write()
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
}

impl Vfs for StdVfs {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        Ok(wrap(read_write().create_new(true).open(path)?))
    }

    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        let mut options = read_write();
        options.create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        Ok(wrap(options.open(path)?))
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        // Checked first: a link could redirect a write, and a pipe could block a read.
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        Ok(wrap(read_write().open(path)?))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
        fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect()
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        directory(path)?.sync_all()
    }

    fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        Ok(wrap(directory(path)?))
    }

    #[cfg(unix)]
    fn place(&self, dir: &Path) -> io::Result<Identity> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        let own = fs::metadata(dir)?;
        let mut place = dir.as_os_str().as_bytes().to_vec();
        for above in dir.ancestors() {
            let found = fs::metadata(above)?;
            if found.dev() != own.dev() {
                break;
            }
            place.extend(found.ino().to_le_bytes());
        }
        let digest = boundsdb_types::sha256(&place);
        Ok(Identity {
            file: digest.iter().map(|byte| format!("{byte:02x}")).collect(),
            length: None,
            changed: (own.ctime(), own.ctime_nsec()),
            linked: false,
        })
    }

    #[cfg(not(unix))]
    fn place(&self, _: &Path) -> io::Result<Identity> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn tick(&self) {
        // Longer than a clock tick, the step of change times before Linux 6.13.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

impl VfsFile for StdFile {
    fn try_lock(&self) -> Result<(), TryLockError> {
        self.0.try_lock()
    }

    #[cfg(unix)]
    fn is_at(&self, path: &Path) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let held = self.0.metadata()?;
        match fs::symlink_metadata(path) {
            Ok(named) => Ok((named.dev(), named.ino()) == (held.dev(), held.ino())),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(not(unix))]
    fn is_at(&self, _: &Path) -> io::Result<bool> {
        Ok(true)
    }

    fn length(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    #[cfg(unix)]
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.0, buffer, offset)
    }

    #[cfg(unix)]
    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(&self.0, data, offset)
    }

    #[cfg(windows)]
    fn read_at(&self, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buffer.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(&self.0, buffer, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buffer = &mut buffer[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    fn write_at(&self, mut data: &[u8], mut offset: u64) -> io::Result<()> {
        while !data.is_empty() {
            match std::os::windows::fs::FileExt::seek_write(&self.0, data, offset) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    data = &data[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    fn truncate(&self, length: u64) -> io::Result<()> {
        self.0.set_len(length)
    }

    #[cfg(unix)]
    fn owner_and_mode(&self) -> io::Result<OwnerMode> {
        use std::os::unix::fs::MetadataExt;
        let found = self.0.metadata()?;
        Ok(OwnerMode {
            uid: found.uid(),
            gid: found.gid(),
            mode: found.mode(),
        })
    }

    #[cfg(not(unix))]
    fn owner_and_mode(&self) -> io::Result<OwnerMode> {
        Ok(OwnerMode::default())
    }

    #[cfg(unix)]
    fn keep_owner_and_mode(&self, of: OwnerMode) -> io::Result<()> {
        keep_owner_and_mode_with(&self.0, of, |file, uid, gid| {
            std::os::unix::fs::fchown(file, uid, gid)
        })
    }

    #[cfg(not(unix))]
    fn keep_owner_and_mode(&self, _: OwnerMode) -> io::Result<()> {
        Ok(())
    }

    #[cfg(unix)]
    fn identity(&self) -> io::Result<Identity> {
        use std::os::unix::fs::MetadataExt;
        let found = self.0.metadata()?;
        Ok(Identity {
            file: found.ino().to_string(),
            length: Some(found.len()),
            changed: (found.ctime(), found.ctime_nsec()),
            // Not `!= 1`: a file system may report 0.
            linked: found.nlink() > 1,
        })
    }

    #[cfg(not(unix))]
    fn identity(&self) -> io::Result<Identity> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn save_all(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        return crate::syncfs::save_all(&self.0);
        #[cfg(not(target_os = "linux"))]
        self.0.sync_all()
    }
}

#[cfg(unix)]
pub(crate) type Chown = fn(&File, Option<u32>, Option<u32>) -> io::Result<()>;

/// `chown` is a parameter so that a test can refuse it without a second user.
#[cfg(unix)]
pub(crate) fn keep_owner_and_mode_with(
    file: &File,
    old: OwnerMode,
    chown: Chown,
) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let new = file.metadata()?;
    // Through the handle, so that no link can redirect either change.
    let uid = (old.uid != new.uid()).then_some(old.uid);
    let gid = (old.gid != new.gid()).then_some(old.gid);
    // Apart, so that a refused owner does not lose the group; a refusal must not stop an open.
    let set = |uid, gid| {
        use io::ErrorKind::{InvalidInput, PermissionDenied};
        match chown(file, uid, gid) {
            // InvalidInput (EINVAL): the user namespace of a container does not map that ID.
            Err(e) if matches!(e.kind(), PermissionDenied | InvalidInput) => Ok(false),
            result => result.map(|()| true),
        }
    };
    // Until the group is the old one, it gets no more than everyone does.
    let cut = old.mode & (!0o070 | (old.mode & 0o007) << 3);
    file.set_permissions(fs::Permissions::from_mode(cut))?;
    if set(None, gid)? || gid.is_none() {
        file.set_permissions(fs::Permissions::from_mode(old.mode))?;
    }
    // Last: a process that has given the file away may no longer set its mode.
    set(uid, None).map(drop)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};

    use boundsdb_types::{DatabaseId, ErrorCode};

    use super::*;
    use crate::{Store, StoreLimits};

    /// `StdVfs` that keeps a duplicate of every handle, as a child process
    /// does between fork and exec.
    #[derive(Default)]
    struct Duplicated(Mutex<Vec<File>>, AtomicBool);

    impl Duplicated {
        fn hand_out(&self, file: File) -> io::Result<Box<dyn VfsFile>> {
            self.0.lock().unwrap().push(file.try_clone()?);
            Ok(wrap(file))
        }
    }

    impl Vfs for Duplicated {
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
            self.hand_out(read_write().create_new(true).open(path)?)
        }
        fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            StdVfs.create_private(path)
        }
        fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            self.hand_out(read_write().open(path)?)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            StdVfs.rename(from, to)
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            StdVfs.remove(path)
        }
        fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
            StdVfs.list(path)
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            match self.1.load(SeqCst) {
                true => Err(io::Error::other("refused")),
                false => StdVfs.sync_dir(path),
            }
        }
        fn open_dir(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
            StdVfs.open_dir(path)
        }
        fn place(&self, dir: &Path) -> io::Result<Identity> {
            StdVfs.place(dir)
        }
        fn tick(&self) {
            StdVfs.tick()
        }
    }

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn identity_changes_with_every_foreign_change() {
        use std::os::unix::fs::PermissionsExt;

        let name = format!("boundsdb-identity-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _cleanup = Temp(path.clone());
        fs::create_dir(&path).unwrap();
        let dir = StdVfs.resolve(&path).unwrap().join("db");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("file");
        fs::write(&file, "bytes").unwrap();
        let identity = |path: &Path| StdVfs.open(path).unwrap().identity().unwrap();
        // A change within one tick of the clock can keep the time.
        let after = |change: &dyn Fn()| {
            let before = identity(&file);
            StdVfs.tick();
            change();
            (before, identity(&file))
        };

        assert!(!identity(&file).linked);
        let second = dir.join("second");
        fs::hard_link(&file, &second).unwrap();
        assert!(identity(&file).linked);
        fs::remove_file(second).unwrap();

        // As open step 2c does to a `LOCK` whose time is not older than its note.
        let empty = dir.join("empty");
        fs::write(&empty, "").unwrap();
        let before = identity(&empty);
        StdVfs.tick();
        StdVfs.open(&empty).unwrap().truncate(0).unwrap();
        assert_ne!(identity(&empty).changed, before.changed, "a cut to 0");

        let (before, second) = after(&|| drop(StdVfs.open(&file).unwrap()));
        assert_eq!(before, second, "a second open");
        let (before, now) = after(&|| {
            let file = StdVfs.open(&file).unwrap();
            file.write_at(b"bytes", 0).unwrap();
        });
        assert_ne!(before.changed, now.changed, "an equal overwrite");
        let (before, now) = after(&|| {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        });
        assert_ne!(before.changed, now.changed, "chmod");
        // A copy that keeps mode and modification time, as `cp -a` does.
        let (before, now) = after(&|| {
            let (copy, modified) = (dir.join("copy"), fs::metadata(&file).unwrap());
            fs::copy(&file, &copy).unwrap();
            let opened = File::options().write(true).open(&copy).unwrap();
            opened.set_modified(modified.modified().unwrap()).unwrap();
            fs::rename(&copy, &file).unwrap();
        });
        assert!(before.file != now.file && before.length == now.length);

        let place = StdVfs.place(&dir).unwrap();
        assert_eq!(StdVfs.place(&dir).unwrap(), place);
        let moved = dir.with_file_name("moved");
        fs::rename(&dir, &moved).unwrap();
        assert_ne!(StdVfs.place(&moved).unwrap().file, place.file);
        // Back under its old name, the directory keeps its path and inodes.
        fs::rename(&moved, &dir).unwrap();
        assert_eq!(StdVfs.place(&dir).unwrap().file, place.file);

        let before = StdVfs.place(&dir).unwrap();
        StdVfs.tick();
        fs::write(dir.join("new"), "x").unwrap();
        let now = StdVfs.place(&dir).unwrap();
        assert_ne!(now.changed, before.changed, "a new entry");

        // Moved into a new parent with the same path: only an inode above it differs.
        let parent = dir.parent().unwrap().to_owned();
        let other = parent.with_file_name("other");
        fs::create_dir(&other).unwrap();
        fs::rename(&dir, other.join("db")).unwrap();
        fs::remove_dir(&parent).unwrap();
        fs::rename(&other, &parent).unwrap();
        assert_ne!(StdVfs.place(&dir).unwrap().file, now.file);
    }

    #[cfg(unix)]
    #[test]
    fn a_foreign_file_is_no_note() {
        use std::os::unix::fs::MetadataExt;

        let path = std::env::temp_dir().join(format!("boundsdb-note-{}", std::process::id()));
        let _cleanup = Temp(path.clone());
        fs::create_dir(&path).unwrap();
        let db = path.join("db");
        let limits = StoreLimits::default();
        drop(Store::init(Arc::new(StdVfs), &db, limits, DatabaseId([1; 16])).unwrap());
        let long = [b"LOCK ".as_slice(), &[b'x'; 2000]].concat();
        for (name, bytes) in [
            ("short", b"LOCK my own file\n".to_vec()),
            ("text", b"not a note of anybody\n".to_vec()),
            ("long", long),
            ("empty", Vec::new()),
            ("zeros", vec![0; 1024]),
        ] {
            let outside = path.join(name);
            fs::write(&outside, &bytes).unwrap();
            let note = db.join("settled");
            fs::remove_file(&note).unwrap();
            fs::hard_link(&outside, &note).unwrap();
            drop(Store::open(Arc::new(StdVfs), &db, limits).unwrap());
            assert!(fs::read(&outside).unwrap() == bytes, "{name}");
            let own = fs::read(&note).unwrap();
            assert!(own.starts_with(b"LOCK ") && own.len() == 1024, "{name}");
            let inode = |path: &Path| fs::metadata(path).unwrap().ino();
            assert_ne!(inode(&note), inode(&outside), "{name}");
        }
    }

    #[test]
    fn closing_unlocks_the_file_for_a_duplicate_handle() {
        let path = std::env::temp_dir().join(format!("boundsdb-unlock-{}", std::process::id()));
        let _cleanup = Temp(path.clone());
        let kept = Arc::new(Duplicated::default());
        let limits = StoreLimits::default();
        // Another test that starts a process can hold a lock from fork to exec,
        // which the duplicates here stand for; nothing may wait for it.
        let open = |vfs: Arc<dyn Vfs>| Store::open(vfs, &path, limits).map(drop);
        drop(Store::init(kept.clone(), &path, limits, DatabaseId([1; 16])).unwrap());
        open(Arc::new(StdVfs)).expect("after init and close");
        open(kept.clone()).expect("an open through the duplicated handles");
        open(Arc::new(StdVfs)).expect("after a close");

        // A refused open and a refused init release the lock as well.
        fs::write(path.join("boot-0"), b"damaged").unwrap();
        for _ in 0..2 {
            let error = open(kept.clone()).unwrap_err();
            assert_eq!(error.code, ErrorCode::Corrupt, "{error}");
        }
        fs::remove_dir_all(&path).unwrap();
        // It fails at the first sync, after it has locked `LOCK`.
        kept.1.store(true, SeqCst);
        let refused = Store::init(kept.clone(), &path, limits, DatabaseId([1; 16]));
        assert_eq!(refused.err().map(|e| e.code), Some(ErrorCode::IoError));
        kept.1.store(false, SeqCst);
        let error = open(Arc::new(StdVfs)).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotADatabase, "{error}");
        assert!(!kept.0.lock().unwrap().is_empty());
    }
}
