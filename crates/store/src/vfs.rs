use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Every file operation of the store, so that tests can replace the file system.
pub trait Vfs: Send + Sync {
    /// The real absolute path of an existing entry.
    fn resolve(&self, path: &Path) -> io::Result<PathBuf>;
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Creates a file for reading and writing; fails if the name exists.
    fn create(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// `create`, on Unix with mode 0600 from the start, so that a copy is never
    /// open to more users than the file that it replaces.
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    /// Opens an existing regular file for reading and writing. Anything else,
    /// a symbolic link included, is `InvalidData`.
    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path) -> io::Result<()>;
    fn list(&self, path: &Path) -> io::Result<Vec<OsString>>;
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
}

pub trait VfsFile: Send + Sync {
    /// Takes the exclusive lock without waiting; dropping the file releases it.
    fn try_lock(&self) -> Result<(), TryLockError>;
    /// Whether `path` still names this file, by device and inode on Unix.
    /// Elsewhere the standard library has no stable identity: always true.
    fn is_at(&self, path: &Path) -> io::Result<bool>;
    fn length(&self) -> io::Result<u64>;
    /// Fills the whole buffer or fails.
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()>;
    fn sync(&self) -> io::Result<()>;
    fn truncate(&self, length: u64) -> io::Result<()>;
    /// Takes the mode of the file at `path`, and its owner and group as far as
    /// permitted, so that replacing it locks nobody out. The group bits are cut
    /// to the bits for others when the group cannot be kept.
    fn keep_owner_and_mode(&self, path: &Path) -> io::Result<()>;
}

pub struct StdVfs;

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
        Ok(Box::new(read_write().create_new(true).open(path)?))
    }

    fn create_private(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        let mut options = read_write();
        options.create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        Ok(Box::new(options.open(path)?))
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn VfsFile>> {
        // Checked first: a link could redirect a write, and a pipe could block a read.
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        Ok(Box::new(read_write().open(path)?))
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

impl VfsFile for File {
    fn try_lock(&self) -> Result<(), TryLockError> {
        File::try_lock(self)
    }

    #[cfg(unix)]
    fn is_at(&self, path: &Path) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let held = self.metadata()?;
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
        Ok(self.metadata()?.len())
    }

    #[cfg(unix)]
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buffer, offset)
    }

    #[cfg(unix)]
    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, data, offset)
    }

    #[cfg(windows)]
    fn read_at(&self, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buffer.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(self, buffer, offset) {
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
            match std::os::windows::fs::FileExt::seek_write(self, data, offset) {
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
        self.sync_all()
    }

    fn truncate(&self, length: u64) -> io::Result<()> {
        self.set_len(length)
    }

    #[cfg(unix)]
    fn keep_owner_and_mode(&self, path: &Path) -> io::Result<()> {
        keep_owner_and_mode_with(self, path, |file, uid, gid| {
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
