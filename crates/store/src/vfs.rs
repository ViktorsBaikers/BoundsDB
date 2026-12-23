use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Every file operation of the store, so that tests can replace the file system.
pub trait Vfs: Send + Sync {
    /// The real absolute path of an existing entry.
    fn resolve(&self, path: &Path) -> io::Result<PathBuf>;
    /// Creates one directory; fails if the name exists.
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Creates a file for reading and writing; fails if the name exists.
    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// `create`, on Unix with mode 0600 from the start, so that a copy is never
    /// open to more users than the file that it replaces.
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
    /// Takes the mode of the file at `path`, and its owner and group as far as
    /// permitted, so that replacing it locks nobody out. The group bits are cut
    /// to the bits for others when the group cannot be kept.
    fn keep_owner_and_mode(&self, path: &Path) -> io::Result<()>;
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

impl Vfs for StdVfs {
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
        #[cfg(not(windows))]
        let directory = File::open(path)?;
        #[cfg(windows)]
        let directory = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            read_write()
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?
        };
        directory.sync_all()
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
    fn keep_owner_and_mode(&self, path: &Path) -> io::Result<()> {
        keep_owner_and_mode_with(&self.0, path, |file, uid, gid| {
            std::os::unix::fs::fchown(file, uid, gid)
        })
    }

    #[cfg(not(unix))]
    fn keep_owner_and_mode(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
pub(crate) type Chown = fn(&File, Option<u32>, Option<u32>) -> io::Result<()>;

/// `chown` is a parameter so that a test can refuse it without a second user.
#[cfg(unix)]
pub(crate) fn keep_owner_and_mode_with(file: &File, path: &Path, chown: Chown) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (old, new) = (fs::symlink_metadata(path)?, file.metadata()?);
    if !old.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    // Through the handle, so that no link can redirect either change.
    let uid = (old.uid() != new.uid()).then_some(old.uid());
    let gid = (old.gid() != new.gid()).then_some(old.gid());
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
    let cut = old.mode() & (!0o070 | (old.mode() & 0o007) << 3);
    file.set_permissions(fs::Permissions::from_mode(cut))?;
    if set(None, gid)? || gid.is_none() {
        file.set_permissions(old.permissions())?;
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
    }

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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
