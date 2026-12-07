//! The three group schemas in an identity's file: the enrollment catalog, the
//! retained operations and the change stamp, plus the optional archive.
use super::{groups, GroupLimits};
use crate::stores::StoreError;
use groups::enrollment::{Enrollment, EnrollmentError};
use prns_groups_store::StoreIncarnation;
use prns_groups_store_redb::change;
use redb::{Database, ReadableDatabase, WriteTransaction};

const INCARNATION_BYTES: usize = 24;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SchemaError {
    #[error("the identity store failed")]
    Store(#[source] StoreError),
    #[error("the group service rejected its stored state")]
    Group(#[source] groups::Error),
    #[error("the group database failed")]
    Database(#[source] redb::Error),
    #[error("the operating system entropy source failed")]
    Entropy(#[source] getrandom::Error),
}
impl From<StoreError> for SchemaError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
impl From<groups::Error> for SchemaError {
    fn from(error: groups::Error) -> Self {
        Self::Group(error)
    }
}

fn database_error(error: impl Into<redb::Error>) -> SchemaError {
    SchemaError::Database(error.into())
}

fn storage_error(error: prns_groups_store_redb::RedbError) -> SchemaError {
    SchemaError::Group(groups::Error::Storage(error))
}

fn enrollment_error(error: EnrollmentError) -> SchemaError {
    SchemaError::Group(groups::Error::Enrollment(error))
}

fn incarnation() -> Result<StoreIncarnation, SchemaError> {
    let mut entropy = prns_core::entropy::RuntimeEntropy::try_new(getrandom::fill)
        .map_err(SchemaError::Entropy)?;
    loop {
        let mut bytes = [0; INCARNATION_BYTES];
        entropy.fill_random(&mut bytes);
        if let Ok(value) = StoreIncarnation::new(bytes) {
            return Ok(value);
        }
    }
}

pub(super) fn initialize(
    transaction: &WriteTransaction,
    identity: groups::IdentityHash,
    limits: GroupLimits,
) -> Result<(), SchemaError> {
    Enrollment::initialize_with_limits_in(transaction, identity, limits.catalog)
        .map_err(enrollment_error)?;
    groups::retained::initialize_in(transaction, identity, limits.retention)?;
    change::initialize_in(transaction, incarnation()?).map_err(storage_error)?;
    #[cfg(feature = "archive")]
    match limits.archive {
        crate::GroupArchive::Off => {}
        crate::GroupArchive::Keep(archive) => {
            groups::archive::initialize_in(transaction, identity, archive)
                .map_err(storage_error)?;
        }
    }
    Ok(())
}

pub(super) fn validate(
    database: &Database,
    identity: groups::IdentityHash,
) -> Result<(), SchemaError> {
    let read = database.begin_read().map_err(database_error)?;
    Enrollment::validate_in(&read, identity).map_err(enrollment_error)?;
    groups::retained::validate_in(&read, identity)?;
    groups::archive_selection_in(&read, identity)?;
    if change::read_in(&read).map_err(storage_error)?.is_none() {
        return Err(SchemaError::Group(groups::Error::NotProvisioned));
    }
    Ok(())
}

/// Used only when the group service is added to an identity. The schemas are
/// one unit: if all are absent they are created, if all are present they are
/// kept, and any other mix is kept and rejected as corrupt.
pub(super) fn reconcile(
    database: &Database,
    identity: groups::IdentityHash,
    limits: GroupLimits,
) -> Result<(), SchemaError> {
    let read = database.begin_read().map_err(database_error)?;
    let catalog = match Enrollment::validate_in(&read, identity) {
        Ok(()) => true,
        Err(EnrollmentError::MissingCatalog) => false,
        Err(error) => return Err(enrollment_error(error)),
    };
    let retained = groups::retained::inspect_in(&read, identity)?.is_some();
    let stamp = change::read_in(&read).map_err(storage_error)?.is_some();
    let archive_selected = groups::archive_selection_in(&read, identity)?;
    match (catalog, retained, stamp) {
        (true, true, true) => Ok(()),
        (false, false, false) if !archive_selected => {
            drop(read);
            let mut write = database.begin_write().map_err(database_error)?;
            write
                .set_durability(redb::Durability::Immediate)
                .map_err(database_error)?;
            initialize(&write, identity, limits)?;
            write.commit().map_err(database_error)
        }
        _ => Err(SchemaError::Group(groups::Error::Corrupt)),
    }
}
