//! Typed mailbox failures.

use crate::record::LocalRecordId;

use super::format::MetaKey;
use super::limits::MailboxLimitsError;

/// Why a mailbox request did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MailboxFailure {
    /// The database owner's lane is full. Retrying later can succeed.
    #[error("the database owner is busy")]
    Busy,
    /// A record quota is full. Nothing was written.
    #[error("the {0:?} quota is full")]
    Capacity(MailboxQuota),
    /// The database could not complete the transaction. Retrying later can succeed.
    #[error("the database failed: {0}")]
    Storage(#[from] StorageFailure),
    /// The mailbox tables do not hold a valid format 1 mailbox.
    #[error("the mailbox is corrupt: {0}")]
    Corrupt(#[from] MailboxCorruption),
    /// [`crate::initialize_mailbox`] found mailbox tables already present.
    #[error("the mailbox is already initialized")]
    AlreadyInitialized,
    /// [`crate::initialize_mailbox`] was given unusable limits.
    #[error(transparent)]
    InvalidLimits(#[from] MailboxLimitsError),
    /// The database owner answered with the reply to a different request.
    #[error("the database owner answered a different request")]
    UnexpectedReply,
}

/// A record quota of [`crate::MailboxLimits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxQuota {
    OutboundRecords,
    InboundRecords,
    UnverifiedInboundRecords,
}

/// A database failure that does not mean the mailbox is damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StorageFailure {
    #[error("an I/O operation failed")]
    Io,
    #[error("an earlier I/O failure left the database unusable until reopened")]
    PreviousIo,
    #[error("the database is closed")]
    DatabaseClosed,
    #[error("a database lock was poisoned")]
    LockPoisoned,
    #[error("another transaction is in progress")]
    TransactionInProgress,
    #[error("the database is already open")]
    DatabaseAlreadyOpen,
    #[error("the database refused the operation")]
    Refused,
}

/// What made the mailbox unreadable. Opening never repairs a mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MailboxCorruption {
    #[error("the database file is corrupted")]
    Database,
    #[error("the database needs a file format upgrade")]
    UpgradeRequired,
    #[error("a mailbox table is missing")]
    MissingTable,
    #[error("a mailbox table has the wrong key or value type")]
    TableType,
    #[error("metadata {0:?} is missing")]
    MissingMetadata(MetaKey),
    #[error("mailbox format {found} is not format 1")]
    UnsupportedFormat { found: u64 },
    #[error("the stored limits are invalid")]
    InvalidLimits,
    #[error("metadata {0:?} does not match the records")]
    Counter(MetaKey),
    #[error("record {0:?} has invalid metadata")]
    RecordMetadata(LocalRecordId),
    #[error("record {0:?} does not hold a valid LXMF message")]
    RecordWire(LocalRecordId),
    #[error("the inbound message index disagrees with record {0:?}")]
    InboundIndex(LocalRecordId),
    #[error("the send queue disagrees with record {0:?}")]
    QueuedIndex(LocalRecordId),
    #[error("record ID zero is reserved")]
    ReservedRecordId,
    #[error("the record ID space is used up")]
    RecordIdsExhausted,
}

impl From<redb::Error> for MailboxFailure {
    fn from(error: redb::Error) -> Self {
        match error {
            redb::Error::Io(_) => Self::Storage(StorageFailure::Io),
            redb::Error::PreviousIo => Self::Storage(StorageFailure::PreviousIo),
            redb::Error::DatabaseClosed => Self::Storage(StorageFailure::DatabaseClosed),
            redb::Error::LockPoisoned(_) => Self::Storage(StorageFailure::LockPoisoned),
            redb::Error::TransactionInProgress | redb::Error::ReadTransactionStillInUse(_) => {
                Self::Storage(StorageFailure::TransactionInProgress)
            }
            redb::Error::DatabaseAlreadyOpen => Self::Storage(StorageFailure::DatabaseAlreadyOpen),
            redb::Error::Corrupted(_) | redb::Error::RepairAborted => {
                Self::Corrupt(MailboxCorruption::Database)
            }
            redb::Error::UpgradeRequired(_) => Self::Corrupt(MailboxCorruption::UpgradeRequired),
            redb::Error::TableDoesNotExist(_) => Self::Corrupt(MailboxCorruption::MissingTable),
            redb::Error::TableTypeMismatch { .. }
            | redb::Error::TableIsMultimap(_)
            | redb::Error::TableIsNotMultimap(_)
            | redb::Error::TypeDefinitionChanged { .. } => {
                Self::Corrupt(MailboxCorruption::TableType)
            }
            // redb::Error is non_exhaustive; the remaining variants are misuse
            // (savepoints, ordering, table reopening) this crate never causes.
            _ => Self::Storage(StorageFailure::Refused),
        }
    }
}

macro_rules! from_redb {
    ($($error:ty),+) => {
        $(impl From<$error> for MailboxFailure {
            fn from(error: $error) -> Self {
                Self::from(redb::Error::from(error))
            }
        })+
    };
}

from_redb!(
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);
