//! Private files and directories for state that only the current user may read.
//!
//! Every function opens the path once, without following a symlink in its final
//! component, and then checks the opened handle: its type, its owner (the
//! effective user), its mode (no group or other access) and, for files, a link
//! count of one. Ancestor directories are the caller's responsibility; a process
//! that can rename them can still redirect these paths.
//!
//! An I/O error can follow a successful create or rename. Callers decide how to
//! reconcile that uncertainty; nothing here deletes or repairs existing state.
//! Only Unix is supported; elsewhere every check returns
//! [`Error::UnsupportedPlatform`].

use std::{fmt, fs::File, path::Path};

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The path is a symlink, or not the expected kind of file.
    UnsafePath,
    /// Group or other users have access, or the file has more than one link.
    UnsafePermissions,
    /// Another user owns the path.
    UnsafeOwner,
    UnsupportedPlatform,
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "private file I/O failed: {error}"),
            Self::UnsafePath => {
                formatter.write_str("path is a symlink or not the expected file type")
            }
            Self::UnsafePermissions => {
                formatter.write_str("path is accessible to other users or has more than one link")
            }
            Self::UnsafeOwner => formatter.write_str("path is owned by another user"),
            Self::UnsupportedPlatform => {
                formatter.write_str("private files are only supported on Unix")
            }
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::UnsafePath
            | Self::UnsafePermissions
            | Self::UnsafeOwner
            | Self::UnsupportedPlatform => None,
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// How [`open_private_file`] opens an existing file.
#[derive(Clone, Copy, Debug)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// Create one new private directory (mode `0700`) and sync its parent.
/// Ancestors are not created, and an existing path is an error.
pub fn create_private_directory(path: &Path) -> Result<()> {
    platform::create_private_directory(path)?;
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

/// Check that an existing directory is private to the current user.
pub fn check_private_directory(path: &Path) -> Result<()> {
    platform::open_private_directory(path).map(drop)
}

/// Open an existing private file. Returns `None` only when nothing exists at
/// `path`; a symlink or a file that is not private is an error.
pub fn open_private_file(path: &Path, access: Access) -> Result<Option<File>> {
    platform::open_private_file(path, access)
}

/// Create a new private read/write file (mode `0600`). An existing path,
/// including a dangling symlink, is an error. The caller writes the content and
/// syncs the file and its directory.
pub fn create_private_file(path: &Path) -> Result<File> {
    platform::create_private_file(path)
}

/// Sync a directory so that entries created or renamed in it are durable.
pub fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::{Access, Error, Result};
    use rustix::{
        fs::{Mode, OFlags},
        io::Errno,
        process::geteuid,
    };
    use std::{
        fs::{DirBuilder, File, Metadata},
        os::unix::fs::{DirBuilderExt, MetadataExt},
        path::Path,
    };

    const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
    const PRIVATE_FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);
    const GROUP_AND_OTHER_ACCESS: u32 = 0o077;

    enum Kind {
        Directory,
        File,
    }

    pub(super) fn create_private_directory(path: &Path) -> Result<()> {
        DirBuilder::new()
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(path)?;
        open_private_directory(path).map(drop)
    }

    pub(super) fn open_private_directory(path: &Path) -> Result<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let directory = open(path, flags, Mode::empty())?;
        check(&directory.metadata()?, Kind::Directory)?;
        Ok(directory)
    }

    pub(super) fn open_private_file(path: &Path, access: Access) -> Result<Option<File>> {
        let access = match access {
            Access::ReadOnly => OFlags::RDONLY,
            Access::ReadWrite => OFlags::RDWR,
        };
        let flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = match open(path, flags, Mode::empty()) {
            Ok(file) => file,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        check(&file.metadata()?, Kind::File)?;
        Ok(Some(file))
    }

    pub(super) fn create_private_file(path: &Path) -> Result<File> {
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = open(path, flags, PRIVATE_FILE_MODE)?;
        check(&file.metadata()?, Kind::File)?;
        Ok(file)
    }

    fn open(path: &Path, flags: OFlags, mode: Mode) -> Result<File> {
        match rustix::fs::open(path, flags, mode) {
            Ok(descriptor) => Ok(File::from(descriptor)),
            Err(Errno::LOOP | Errno::NOTDIR) => Err(Error::UnsafePath),
            Err(errno) => Err(Error::Io(errno.into())),
        }
    }

    fn check(metadata: &Metadata, kind: Kind) -> Result<()> {
        let expected_type = match kind {
            Kind::Directory => metadata.is_dir(),
            Kind::File => metadata.is_file(),
        };
        if !expected_type {
            return Err(Error::UnsafePath);
        }
        if metadata.uid() != geteuid().as_raw() {
            return Err(Error::UnsafeOwner);
        }
        let shared_links = match kind {
            Kind::Directory => false,
            Kind::File => metadata.nlink() != 1,
        };
        if metadata.mode() & GROUP_AND_OTHER_ACCESS != 0 || shared_links {
            return Err(Error::UnsafePermissions);
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod platform {
    use super::{Access, Error, Result};
    use std::{fs::File, path::Path};

    pub(super) fn create_private_directory(_path: &Path) -> Result<()> {
        Err(Error::UnsupportedPlatform)
    }

    pub(super) fn open_private_directory(_path: &Path) -> Result<File> {
        Err(Error::UnsupportedPlatform)
    }

    pub(super) fn open_private_file(_path: &Path, _access: Access) -> Result<Option<File>> {
        Err(Error::UnsupportedPlatform)
    }

    pub(super) fn create_private_file(_path: &Path) -> Result<File> {
        Err(Error::UnsupportedPlatform)
    }
}

#[cfg(all(test, unix))]
mod tests;
