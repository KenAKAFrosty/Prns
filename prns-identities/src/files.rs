use crate::{Error, Result};
use prns_storage::files as shared;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

/// The name of the lock file inside every root this crate creates.
pub(crate) const LOCK_FILE: &str = "owner.lock";
/// Appended to a root's name while the root is being built.
const PARTIAL_SUFFIX: &str = ".partial";

impl From<shared::Error> for Error {
    fn from(error: shared::Error) -> Self {
        match error {
            shared::Error::Io(error) => Self::Io(error),
            shared::Error::UnsafePath => Self::UnsafePath,
            shared::Error::UnsafePermissions => Self::UnsafePermissions,
            shared::Error::UnsafeOwner => Self::UnsafeOwner,
            shared::Error::UnsupportedPlatform => Self::UnsupportedPlatform,
        }
    }
}

/// The file a publication writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    /// A new root directory, renamed into place once complete.
    Root,
    Catalog(CatalogChange),
    Key,
    RetainedKey,
    AnnounceState,
}

/// Why the catalog is being rewritten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogChange {
    Initial,
    Update,
    CreateRequest,
    CreateRetire,
    CreateResult,
    CreatePrune,
}

/// The points in a publication after which an interruption leaves a distinct
/// state on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Boundary {
    StageWritten,
    StageSynced,
    Renamed,
    DirectorySynced,
}

/// Lets unit tests stop a publication at a boundary, leaving the files exactly
/// as a crash at that point would. Outside tests it holds nothing and every
/// check succeeds.
#[derive(Default)]
pub(crate) struct Interrupt {
    #[cfg(test)]
    hook: Option<Box<dyn Fn(Family, Boundary) -> bool + Send + Sync>>,
}

impl Interrupt {
    #[cfg(test)]
    pub(crate) fn at(hook: impl Fn(Family, Boundary) -> bool + Send + Sync + 'static) -> Self {
        Self {
            hook: Some(Box::new(hook)),
        }
    }

    #[cfg(test)]
    pub(crate) fn check(&self, family: Family, boundary: Boundary) -> Result<()> {
        match &self.hook {
            Some(hook) if hook(family, boundary) => Err(Error::Io(std::io::Error::other(
                "publication interrupted by a test",
            ))),
            Some(_) | None => Ok(()),
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn check(&self, _family: Family, _boundary: Boundary) -> Result<()> {
        Ok(())
    }
}

pub(crate) fn new_directory(path: &Path) -> Result<()> {
    shared::create_private_directory(path).map_err(Into::into)
}
pub(crate) fn check_directory(path: &Path) -> Result<()> {
    shared::check_private_directory(path).map_err(Into::into)
}
pub(crate) fn open_file(path: &Path, access: shared::Access) -> Result<Option<File>> {
    shared::open_private_file(path, access).map_err(Into::into)
}
pub(crate) fn exists(path: &Path) -> Result<bool> {
    Ok(open_file(path, shared::Access::ReadOnly)?.is_some())
}
pub(crate) fn new_file(path: &Path) -> Result<File> {
    shared::create_private_file(path).map_err(Into::into)
}
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    shared::sync_directory(path).map_err(Into::into)
}

pub(crate) fn read_bounded(path: &Path, maximum: usize) -> Result<Option<Vec<u8>>> {
    let Some(mut file) = open_file(path, shared::Access::ReadOnly)? else {
        return Ok(None);
    };
    let size = usize::try_from(file.metadata()?.len()).map_err(|_| Error::Bounds)?;
    if size > maximum {
        return Err(Error::Bounds);
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|_| Error::Bounds)?;
    Read::by_ref(&mut file)
        .take((maximum as u64) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() != size {
        return Err(Error::Corrupt);
    }
    Ok(Some(bytes))
}

/// Sync an existing file and the directory that names it.
pub(crate) fn sync_published(path: &Path) -> Result<()> {
    open_file(path, shared::Access::ReadOnly)?
        .ok_or(Error::MissingKey)?
        .sync_all()?;
    sync_directory(parent(path)?)
}

/// Remove a file if it exists, then sync its directory.
pub(crate) fn remove(path: &Path) -> Result<()> {
    if exists(path)? {
        fs::remove_file(path)?;
        sync_directory(parent(path)?)?;
    }
    Ok(())
}

/// Replace `path` with `bytes` through `stage`. The caller holds the root's
/// lock, so any existing stage is a leftover from an interrupted write.
pub(crate) fn replace(
    path: &Path,
    stage: &Path,
    bytes: &[u8],
    family: Family,
    interrupt: &Interrupt,
) -> Result<()> {
    if exists(stage)? {
        fs::remove_file(stage)?;
    }
    let mut file = new_file(stage)?;
    file.write_all(bytes)?;
    interrupt.check(family, Boundary::StageWritten)?;
    file.sync_all()?;
    interrupt.check(family, Boundary::StageSynced)?;
    fs::rename(stage, path)?;
    interrupt.check(family, Boundary::Renamed)?;
    sync_directory(parent(path)?)?;
    interrupt.check(family, Boundary::DirectorySynced)?;
    Ok(())
}

/// Build a new root under a sibling name ending in `.partial`, then rename it
/// to `root` without replacing anything there. `fill` writes the contents
/// while the returned lock is held. A `.partial` sibling left by an
/// interrupted creation is removed first unless another process holds its
/// lock.
pub(crate) fn create_root<T>(
    root: &Path,
    interrupt: &Interrupt,
    fill: impl FnOnce(&Path) -> Result<T>,
) -> Result<(File, T)> {
    if fs::symlink_metadata(root).is_ok() {
        return Err(Error::Io(ErrorKind::AlreadyExists.into()));
    }
    let partial = partial_path(root)?;
    match new_directory(&partial) {
        Ok(()) => {}
        Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
            discard_partial(&partial)?;
            new_directory(&partial)?;
        }
        Err(error) => return Err(error),
    }
    let lock = new_file(&partial.join(LOCK_FILE))?;
    lock.sync_all()?;
    lock.try_lock().map_err(lock_error)?;
    let value = fill(&partial)?;
    interrupt.check(Family::Root, Boundary::StageWritten)?;
    sync_directory(&partial)?;
    interrupt.check(Family::Root, Boundary::StageSynced)?;
    rename_new(&partial, root)?;
    interrupt.check(Family::Root, Boundary::Renamed)?;
    sync_directory(parent(root)?)?;
    interrupt.check(Family::Root, Boundary::DirectorySynced)?;
    Ok((lock, value))
}

/// Open and lock an existing root's lock file.
pub(crate) fn lock_root(root: &Path) -> Result<Option<File>> {
    let Some(lock) = open_file(&root.join(LOCK_FILE), shared::Access::ReadWrite)? else {
        return Ok(None);
    };
    lock.try_lock().map_err(lock_error)?;
    Ok(Some(lock))
}

pub(crate) fn lock_error(error: TryLockError) -> Error {
    match error {
        TryLockError::WouldBlock => Error::Busy,
        TryLockError::Error(error) => Error::Io(error),
    }
}

fn partial_path(root: &Path) -> Result<PathBuf> {
    let mut name = root.file_name().ok_or(Error::UnsafePath)?.to_os_string();
    name.push(PARTIAL_SUFFIX);
    Ok(root.with_file_name(name))
}

fn discard_partial(partial: &Path) -> Result<()> {
    check_directory(partial)?;
    match lock_root(partial)? {
        Some(lock) => {
            fs::remove_dir_all(partial)?;
            drop(lock);
        }
        // Creation makes the lock file first, so a partial root without one
        // is empty unless something else wrote to it.
        None => fs::remove_dir(partial)?,
    }
    Ok(())
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::UnsafePath)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub(crate) fn rename_new(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .map_err(|errno| Error::Io(errno.into()))
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub(crate) fn rename_new(_from: &Path, _to: &Path) -> Result<()> {
    Err(Error::UnsupportedPlatform)
}
