//! Stable failure classifications for applications and foreign bindings. The
//! detailed storage and driver errors stay with their owner. An I/O,
//! unavailable or stopped-worker failure does not prove that an operation had
//! no effect: keep its exact request and recover it.
use crate::{Fault, ServiceFailure};
use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(
    feature = "uniffi-bindings",
    uniffi(name = "IdentitySubmissionFailure")
)]
pub enum SubmissionFailure {
    Full,
    Closed,
    Reentrant,
    Bounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityStorageFailure"))]
pub enum StorageFailure {
    Io { code: Option<i32> },
    Entropy,
    Busy,
    Bounds,
    Corrupt,
    Invariant,
    MissingCatalog,
    MissingKey,
    KeyMismatch,
    KeySourceMismatch,
    WrongAction,
    UnsafePath,
    UnsafePermissions,
    UnsafeOwner,
    UnsupportedPlatform,
    UnsupportedFormat,
    RevisionMismatch { expected: u64, found: u64 },
    ForeignCatalog,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityCreationFailure"))]
pub enum CreationFailure {
    Conflict,
    Expired,
    FutureScope,
    ForeignCatalog,
    Capacity,
    UnknownRequest,
    Pending,
    PruningBlocked,
}

/// Portable public classification, independent of a runtime implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityRuntimeFailure"))]
pub enum RuntimeFailure {
    InvalidConfiguration,
    UnsupportedService,
    Capacity,
    Exhausted,
    UnknownIdentity,
    UnknownService,
    WrongIdentity,
    Busy,
    WrongPhase,
    OwnerStillActive,
    StaleAuthority,
    InvalidEvidence,
    MutationsPending,
    DuplicateMutation,
    InvalidAdmission,
    Terminating,
    StorageNotReady,
    AuthorityUnavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Error))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityApiError"))]
pub enum ApiError {
    InvalidInput,
    InvalidOptions,
    Submission { reason: SubmissionFailure },
    Authority { reason: Fault },
    Storage { reason: StorageFailure },
    Creation { reason: CreationFailure },
    Runtime { reason: RuntimeFailure },
    Driver { reason: ServiceFailure },
    Closing,
    WorkerStopped,
}
impl fmt::Display for SubmissionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Full => "the command queue is full",
            Self::Closed => "the identity owner is closed",
            Self::Reentrant => "the command was submitted from the owner's own worker",
            Self::Bounds => "the command exceeds the owner's bounds",
        })
    }
}

impl fmt::Display for StorageFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { code: Some(code) } => {
                write!(formatter, "storage I/O failed (OS error {code})")
            }
            Self::Io { code: None } => formatter.write_str("storage I/O failed"),
            Self::Entropy => formatter.write_str("the operating system entropy source failed"),
            Self::Busy => formatter.write_str("another owner holds the identity store"),
            Self::Bounds => formatter.write_str("the stored data exceeds its size bound"),
            Self::Corrupt => formatter.write_str("stored data failed its integrity check"),
            Self::Invariant => {
                formatter.write_str("the identity store broke an internal invariant")
            }
            Self::MissingCatalog => formatter.write_str("the identity store has no catalog"),
            Self::MissingKey => formatter.write_str("the identity's key file is missing"),
            Self::KeyMismatch => formatter.write_str("the key file does not match the identity"),
            Self::KeySourceMismatch => {
                formatter.write_str("the key passed in does not match the creation's key source")
            }
            Self::WrongAction => {
                formatter.write_str("the action does not apply to this store operation")
            }
            Self::UnsafePath => {
                formatter.write_str("a store path is a symlink or not the expected file type")
            }
            Self::UnsafePermissions => {
                formatter.write_str("a store path is accessible to other users")
            }
            Self::UnsafeOwner => formatter.write_str("a store path is owned by another user"),
            Self::UnsupportedPlatform => formatter.write_str("the identity store needs Unix"),
            Self::UnsupportedFormat => {
                formatter.write_str("the stored catalog format is not supported")
            }
            Self::RevisionMismatch { expected, found } => write!(
                formatter,
                "the stored catalog is at revision {found}, expected {expected}"
            ),
            Self::ForeignCatalog => {
                formatter.write_str("the stored catalog belongs to another store")
            }
        }
    }
}

impl fmt::Display for CreationFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Conflict => "the request ID was already used for a different creation",
            Self::Expired => "the creation request has expired",
            Self::FutureScope => "the creation request belongs to a newer scope",
            Self::ForeignCatalog => "the creation request belongs to another catalog",
            Self::Capacity => "the creation journal is full",
            Self::UnknownRequest => "no creation with this request ID exists",
            Self::Pending => "the creation has not finished",
            Self::PruningBlocked => "an unfinished creation blocks pruning",
        })
    }
}

impl fmt::Display for RuntimeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidConfiguration => "the runtime configuration is invalid",
            Self::UnsupportedService => "the service is not supported",
            Self::Capacity => "the runtime has no capacity left",
            Self::Exhausted => "a runtime counter would overflow",
            Self::UnknownIdentity => "the runtime does not own this identity",
            Self::UnknownService => "the runtime does not run this service",
            Self::WrongIdentity => "the request names a different identity",
            Self::Busy => "the identity's runtime is busy",
            Self::WrongPhase => "the identity's runtime is in the wrong phase",
            Self::OwnerStillActive => "the previous runtime owner is still active",
            Self::StaleAuthority => "the runtime's authority is stale",
            Self::InvalidEvidence => "the reported runtime evidence is invalid",
            Self::MutationsPending => "admitted mutations are still running",
            Self::DuplicateMutation => "the mutation was already admitted",
            Self::InvalidAdmission => "the admission does not match the runtime",
            Self::Terminating => "the runtime is terminating",
            Self::StorageNotReady => "the service's storage is not ready",
            Self::AuthorityUnavailable => "the catalog authority is unavailable",
        })
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput => formatter.write_str("invalid input"),
            Self::InvalidOptions => formatter.write_str("invalid identity owner options"),
            Self::Submission { reason } => write!(formatter, "command not submitted: {reason}"),
            Self::Authority { reason } => {
                write!(formatter, "catalog refused the operation: {reason}")
            }
            Self::Storage { reason } => write!(formatter, "identity storage failed: {reason}"),
            Self::Creation { reason } => write!(formatter, "identity creation failed: {reason}"),
            Self::Runtime { reason } => write!(formatter, "identity runtime failed: {reason}"),
            Self::Driver { reason } => write!(formatter, "service driver failed: {reason}"),
            Self::Closing => formatter.write_str("the identity owner is closing"),
            Self::WorkerStopped => formatter.write_str("the identity owner's worker has stopped"),
        }
    }
}
impl core::error::Error for ApiError {}
impl From<Fault> for ApiError {
    fn from(reason: Fault) -> Self {
        Self::Authority { reason }
    }
}
impl From<SubmissionFailure> for ApiError {
    fn from(reason: SubmissionFailure) -> Self {
        Self::Submission { reason }
    }
}
