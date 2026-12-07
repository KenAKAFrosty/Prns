//! One redb file per catalog identity, opened once and shared by the services
//! that run on the storage worker.
//!
//! Services borrow a database only inside a job on that worker. Each service
//! owns its own schema in the file.
mod binding;
#[cfg(all(test, unix))]
mod tests;

use crate::MAX_IDENTITIES;
use binding::IdentityDatabase;
use prns_identities_core::IdentityReference;
use prns_storage::{database as physical, files};
use redb::{Database, WriteTransaction};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(crate) enum StoreError {
    #[error("the per-identity cache size is invalid, or all caches together exceed the total")]
    InvalidOptions,
    #[error("could not reserve memory for the identity stores")]
    Allocation,
    #[error("every identity store slot is in use")]
    Capacity,
    #[error("the identity reference has no valid local ID")]
    InvalidReference,
    #[error("the database has no identity binding")]
    MissingBinding,
    #[error("the database is bound to another identity")]
    WrongBinding,
    #[error("an identity store file is unusable")]
    File(#[source] files::Error),
    #[error("an identity store database failed")]
    Database(#[source] redb::Error),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StoreOptions {
    pub per_identity: physical::Options,
    /// The bound for the caches of every identity that can be open at once.
    /// It does not bound file sizes or other allocations.
    pub total_cache_bytes: usize,
}
impl StoreOptions {
    pub(crate) fn validate(self) -> Result<Self, StoreError> {
        let per_identity = self
            .per_identity
            .validate()
            .map_err(|_| StoreError::InvalidOptions)?;
        if MAX_IDENTITIES
            .checked_mul(per_identity.cache_bytes)
            .is_none_or(|required| required > self.total_cache_bytes)
        {
            return Err(StoreError::InvalidOptions);
        }
        Ok(self)
    }
}

struct Entry {
    reference: IdentityReference,
    database: IdentityDatabase,
}

pub(crate) struct Stores {
    root: PathBuf,
    options: StoreOptions,
    entries: Vec<Entry>,
}
impl Stores {
    /// Use an existing private directory. Opening never creates or repairs a
    /// missing directory.
    pub(crate) fn open(root: &Path, options: StoreOptions) -> Result<Self, StoreError> {
        let options = options.validate()?;
        files::check_private_directory(root).map_err(StoreError::File)?;
        let root = std::fs::canonicalize(root)
            .map_err(|error| StoreError::File(files::Error::Io(error)))?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(MAX_IDENTITIES)
            .map_err(|_| StoreError::Allocation)?;
        Ok(Self {
            root,
            options,
            entries,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    fn existing(&mut self, reference: IdentityReference) -> Result<usize, StoreError> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.reference.id == reference.id)
        {
            if self.entries[index].reference != reference {
                return Err(StoreError::WrongBinding);
            }
            return Ok(index);
        }
        if self.entries.len() == MAX_IDENTITIES {
            return Err(StoreError::Capacity);
        }
        let path = binding::path_under(reference, &self.root)?;
        let database = IdentityDatabase::open(&path, reference, self.options.per_identity)?;
        self.entries.push(Entry {
            reference,
            database,
        });
        Ok(self.entries.len() - 1)
    }

    /// Borrow the database of an identity whose file already exists. The
    /// borrow cannot outlive `operation`.
    pub(crate) fn with_existing<R, E: From<StoreError>>(
        &mut self,
        reference: IdentityReference,
        operation: impl FnOnce(&Database) -> Result<R, E>,
    ) -> Result<R, E> {
        let index = self.existing(reference)?;
        operation(self.entries[index].database.database())
    }

    /// A shared handle for a service attachment. The attachment must drop it
    /// before these stores close.
    pub(crate) fn database_handle(
        &mut self,
        reference: IdentityReference,
    ) -> Result<Arc<Database>, StoreError> {
        let index = self.existing(reference)?;
        Ok(self.entries[index].database.database_handle())
    }

    /// Prepare an identity's file when a service is added to it. A new file
    /// gets the binding and `initialize` in one transaction. An existing file
    /// is reopened strictly and handed to `reconcile`; partial or unknown
    /// state is kept and reported, never reset.
    pub(crate) fn prepare<E: From<StoreError>>(
        &mut self,
        reference: IdentityReference,
        initialize: impl FnOnce(&WriteTransaction) -> Result<(), E>,
        reconcile: impl FnOnce(&Database) -> Result<(), E>,
    ) -> Result<(), E> {
        if self
            .entries
            .iter()
            .any(|entry| entry.reference.id == reference.id)
        {
            return self.with_existing(reference, reconcile);
        }
        if self.entries.len() == MAX_IDENTITIES {
            return Err(StoreError::Capacity.into());
        }
        let path = binding::path_under(reference, &self.root)?;
        let exists = files::open_private_file(&path, files::Access::ReadOnly)
            .map_err(StoreError::File)?
            .is_some();
        if exists {
            return self.with_existing(reference, reconcile);
        }
        let database = IdentityDatabase::create_initialized(
            &path,
            reference,
            self.options.per_identity,
            initialize,
        )?;
        self.entries.push(Entry {
            reference,
            database,
        });
        Ok(())
    }
}
