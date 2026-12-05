//! One private redb database file, opened on the storage worker.
//!
//! [`Owner::create_new`] creates a new private file and lets the caller create
//! its tables in one write transaction. [`Owner::open_existing`] opens a file
//! that already exists and lets the caller check its tables in one read
//! transaction. Neither creates what is missing, repairs, replaces or migrates a
//! file: a failure after the file was created leaves it in place for the caller
//! to decide about.
//!
//! Opening is blocking. Open the owner inside [`Worker::start`]'s initializer,
//! so the database and the domain code that borrows it stay on the worker
//! thread. After the initializer, every job opens its own transactions.
//!
//! [`Worker::start`]: crate::Worker::start

use crate::files;
use redb::{Database, ReadTransaction, ReadableDatabase, WriteTransaction};
use std::{
    fmt,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The smallest accepted redb cache, 1 MiB.
pub const MIN_CACHE_BYTES: usize = 1024 * 1024;
/// The largest accepted redb cache, 1 GiB.
pub const MAX_CACHE_BYTES: usize = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// redb's page cache, from [`MIN_CACHE_BYTES`] to [`MAX_CACHE_BYTES`]. It
    /// bounds the cache only: not total memory, the file size or disk space.
    pub cache_bytes: usize,
}
impl Options {
    pub fn validate(self) -> Result<Self, InvalidOptions> {
        if !(MIN_CACHE_BYTES..=MAX_CACHE_BYTES).contains(&self.cache_bytes) {
            return Err(InvalidOptions);
        }
        Ok(self)
    }
}

/// [`Options::cache_bytes`] is outside the accepted range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidOptions;
impl fmt::Display for InvalidOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the redb cache must be between 1 MiB and 1 GiB")
    }
}
impl std::error::Error for InvalidOptions {}

/// Why a database did not open. `E` is the caller's own initialization or
/// validation error.
///
/// A failure can follow a durable commit: the sync that confirms a new file
/// can fail after the commit reached the disk. Never delete or recreate a file
/// because opening it failed; reopen it with [`Owner::open_existing`].
#[derive(Debug)]
pub enum Error<E> {
    InvalidOptions,
    /// The path is unsafe or missing, or a file operation failed. A missing
    /// file is `files::Error::Io` with [`std::io::ErrorKind::NotFound`].
    File(files::Error),
    Database(redb::Error),
    /// The caller's initializer or validator rejected the database.
    Domain(E),
}
impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOptions => InvalidOptions.fmt(formatter),
            Self::File(error) => write!(formatter, "database file: {error}"),
            Self::Database(error) => write!(formatter, "redb: {error}"),
            Self::Domain(error) => write!(formatter, "database contents: {error}"),
        }
    }
}
impl<E: fmt::Debug + fmt::Display> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Database(error) => Some(error),
            Self::InvalidOptions | Self::Domain(_) => None,
        }
    }
}
fn database<E>(error: impl Into<redb::Error>) -> Error<E> {
    Error::Database(error.into())
}
fn io<E>(error: std::io::Error) -> Error<E> {
    Error::File(files::Error::Io(error))
}

/// Make `path` absolute and resolve its parent, which must be a private
/// directory. Resolve once, before handing the path to the worker. The last
/// component is not resolved, so a symlink there is still rejected on open.
/// Ancestors remain the caller's responsibility, as in [`files`].
pub fn private_path(path: &Path) -> Result<PathBuf, files::Error> {
    let absolute = std::path::absolute(path)?;
    let name = absolute.file_name().ok_or(files::Error::UnsafePath)?;
    let parent = absolute.parent().ok_or(files::Error::UnsafePath)?;
    files::check_private_directory(parent)?;
    Ok(std::fs::canonicalize(parent)?.join(name))
}

/// One open redb database and its file lock. It owns no worker, schema or
/// identity; the embedding keeps those.
pub struct Owner {
    database: Arc<Database>,
}
impl Owner {
    /// Create a new private file (mode `0600`) and run `initialize` in its first
    /// write transaction, committed with immediate durability. An existing path
    /// is an error. The initializer must not open another write transaction.
    /// If it fails, nothing it wrote is committed, and the file stays as a
    /// database with no tables.
    pub fn create_new<E>(
        path: &Path,
        options: Options,
        initialize: impl FnOnce(&WriteTransaction) -> Result<(), E>,
    ) -> Result<Self, Error<E>> {
        let options = options.validate().map_err(|_| Error::InvalidOptions)?;
        let path = private_path(path).map_err(Error::File)?;
        let file = files::create_private_file(&path).map_err(Error::File)?;
        let mut builder = Database::builder();
        builder.set_cache_size(options.cache_bytes);
        let database = builder.create_file(file).map_err(self::database)?;
        let mut transaction = database.begin_write().map_err(self::database)?;
        transaction
            .set_durability(redb::Durability::Immediate)
            .map_err(self::database)?;
        initialize(&transaction).map_err(Error::Domain)?;
        transaction.commit().map_err(self::database)?;
        confirm(&path)?;
        Ok(Self {
            database: Arc::new(database),
        })
    }

    /// Open an existing private file and run `validate` in one read
    /// transaction. A missing file is an error, and nothing is created. redb
    /// may recover its last committed state while opening. The final sync also
    /// confirms a creation whose success was never reported.
    pub fn open_existing<E>(
        path: &Path,
        options: Options,
        validate: impl FnOnce(&ReadTransaction) -> Result<(), E>,
    ) -> Result<Self, Error<E>> {
        let options = options.validate().map_err(|_| Error::InvalidOptions)?;
        let path = private_path(path).map_err(Error::File)?;
        if files::open_private_file(&path, files::Access::ReadOnly)
            .map_err(Error::File)?
            .is_none()
        {
            return Err(io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the database file does not exist",
            )));
        }
        let mut builder = Database::builder();
        builder.set_cache_size(options.cache_bytes);
        let database = builder.open(&path).map_err(self::database)?;
        {
            let read = database.begin_read().map_err(self::database)?;
            validate(&read).map_err(Error::Domain)?;
        }
        confirm(&path)?;
        Ok(Self {
            database: Arc::new(database),
        })
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    /// A shared handle to the same database. It keeps the file lock: drop every
    /// handle before reporting that the owner closed. Ordinary domain code
    /// should borrow [`Owner::database`] instead.
    pub fn database_handle(&self) -> Arc<Database> {
        Arc::clone(&self.database)
    }
}

fn confirm<E>(path: &Path) -> Result<(), Error<E>> {
    File::open(path).map_err(io)?.sync_all().map_err(io)?;
    let parent = path.parent().ok_or(Error::File(files::Error::UnsafePath))?;
    files::sync_directory(parent).map_err(Error::File)
}

#[cfg(all(test, unix))]
mod tests;
