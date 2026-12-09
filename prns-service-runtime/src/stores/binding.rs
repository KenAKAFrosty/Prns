//! A redb database permanently bound to one catalog identity.
//!
//! The binding table records the identity's local ID and public hash when the
//! file is created. Opening checks it before any domain schema, so a moved or
//! copied file cannot serve another identity.
use super::StoreError;
use prns_identities_core::IdentityReference;
use prns_storage::database as physical;
use redb::{
    Database, ReadTransaction, ReadableTable, TableDefinition, TableHandle, WriteTransaction,
};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const BINDING: TableDefinition<u8, &[u8]> = TableDefinition::new("prns_identity_scope_v1");
const BINDING_KEY: u8 = 0;
const MAGIC: &[u8; 8] = b"PRNSSCP1";
const ENCODED_BYTES: usize = 48;
const FILE_EXTENSION: &str = "redb";

fn check_reference(reference: IdentityReference) -> Result<(), StoreError> {
    if reference.id.incarnation == [0; 16] || reference.id.sequence == 0 {
        return Err(StoreError::InvalidReference);
    }
    Ok(())
}

/// The file for `reference` under `root`. Only the local ID selects the file;
/// metadata and the public hash never choose another one.
pub(crate) fn path_under(reference: IdentityReference, root: &Path) -> Result<PathBuf, StoreError> {
    check_reference(reference)?;
    let mut name = String::with_capacity(64);
    for byte in reference.id.incarnation {
        write!(&mut name, "{byte:02x}").map_err(|_| StoreError::InvalidReference)?;
    }
    write!(
        &mut name,
        "-{:016x}.{FILE_EXTENSION}",
        reference.id.sequence
    )
    .map_err(|_| StoreError::InvalidReference)?;
    Ok(root.join(name))
}

fn encoded(reference: IdentityReference) -> [u8; ENCODED_BYTES] {
    let mut bytes = [0; ENCODED_BYTES];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..24].copy_from_slice(&reference.id.incarnation);
    bytes[24..32].copy_from_slice(&reference.id.sequence.to_be_bytes());
    bytes[32..].copy_from_slice(reference.public_hash.as_bytes());
    bytes
}

fn database_error(error: impl Into<redb::Error>) -> StoreError {
    StoreError::Database(error.into())
}

fn physical_error<E: From<StoreError>>(error: physical::Error<E>) -> E {
    match error {
        physical::Error::InvalidOptions => StoreError::InvalidOptions.into(),
        physical::Error::File(error) => StoreError::File(error).into(),
        physical::Error::Database(error) => StoreError::Database(error).into(),
        physical::Error::Domain(error) => error,
    }
}

pub(crate) struct IdentityDatabase {
    database: physical::Owner,
}

impl IdentityDatabase {
    /// Create the file, write the binding and run `initialize` in the same
    /// transaction. An existing file is an error.
    pub(crate) fn create_initialized<E: From<StoreError>>(
        path: &Path,
        reference: IdentityReference,
        options: physical::Options,
        initialize: impl FnOnce(&WriteTransaction) -> Result<(), E>,
    ) -> Result<Self, E> {
        check_reference(reference)?;
        let database = physical::Owner::create_new(path, options, |transaction| {
            initialize_binding(transaction, reference)?;
            initialize(transaction)
        })
        .map_err(physical_error)?;
        Ok(Self { database })
    }

    /// Reopen an existing file whose binding matches `reference`. Missing
    /// state is never created.
    pub(crate) fn open(
        path: &Path,
        reference: IdentityReference,
        options: physical::Options,
    ) -> Result<Self, StoreError> {
        check_reference(reference)?;
        let database =
            physical::Owner::open_existing(path, options, |read| validate_binding(read, reference))
                .map_err(physical_error)?;
        Ok(Self { database })
    }

    pub(crate) fn database(&self) -> &Database {
        self.database.database()
    }

    /// A shared handle that keeps the file lock. Drop it before this owner.
    pub(crate) fn database_handle(&self) -> Arc<Database> {
        self.database.database_handle()
    }
}

fn initialize_binding(
    transaction: &WriteTransaction,
    reference: IdentityReference,
) -> Result<(), StoreError> {
    if transaction
        .list_tables()
        .map_err(database_error)?
        .any(|table| table.name() == BINDING.name())
    {
        return Err(StoreError::WrongBinding);
    }
    transaction
        .open_table(BINDING)
        .map_err(database_error)?
        .insert(BINDING_KEY, encoded(reference).as_slice())
        .map_err(database_error)?;
    Ok(())
}

fn validate_binding(
    read: &ReadTransaction,
    reference: IdentityReference,
) -> Result<(), StoreError> {
    let binding = match read.open_table(BINDING) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Err(StoreError::MissingBinding),
        Err(error) => return Err(database_error(error)),
    };
    let value = binding
        .get(BINDING_KEY)
        .map_err(database_error)?
        .ok_or(StoreError::MissingBinding)?;
    if value.value() != encoded(reference) {
        return Err(StoreError::WrongBinding);
    }
    let mut entries = binding.iter().map_err(database_error)?;
    let (key, _) = entries
        .next()
        .ok_or(StoreError::MissingBinding)?
        .map_err(database_error)?;
    if key.value() != BINDING_KEY
        || entries
            .next()
            .transpose()
            .map_err(database_error)?
            .is_some()
    {
        return Err(StoreError::WrongBinding);
    }
    Ok(())
}
