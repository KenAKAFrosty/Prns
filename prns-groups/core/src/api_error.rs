//! Stable, allocation-free outcomes at the public application API boundary.
//! Backend diagnostics remain in their owning implementation. Unavailable does
//! not establish rejection: preserve the request and recover its exact result.
use crate::retry::RetryError;

/// A definite rejected action. This never classifies an ambiguous storage or
/// transport failure, which must retain its original request for recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "GroupRejectionReason"))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RejectionReason {
    /// Selected local storage refused a proven new, uncommitted operation.
    StorageCapacity,
    InvalidInput,
    NoRecipients,
    RequestConflict,
    InvitationExpired,
    NotFound,
    MembershipConflict,
    NotOwner,
    NotJoined,
    AuthenticationFailed,
    AlreadyJoined,
    GroupClosed,
    OwnerMustClose,
    MemberNotFound,
    StaleMembership,
    UnsupportedVersion,
    UnsupportedProfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Error))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "GroupApiError"))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ApiError {
    #[error("invalid input")]
    InvalidInput,
    #[error("rejected: {reason:?}")]
    Rejected { reason: RejectionReason },
    #[error("request id cannot be used")]
    Retry {
        #[source]
        reason: RetryError,
    },
    #[error("group storage is not provisioned")]
    NotProvisioned,
    #[error("group storage is busy")]
    Busy,
    #[error("group storage is full")]
    StorageFull,
    #[error("group storage is unavailable")]
    Unavailable,
    #[error("invalid group configuration")]
    Configuration,
    #[error("group state is corrupt")]
    Corrupt,
    #[error("no trusted clock")]
    Clock,
}
impl ApiError {
    pub const fn rejection_reason(&self) -> Option<RejectionReason> {
        match self {
            Self::InvalidInput => Some(RejectionReason::InvalidInput),
            Self::Rejected { reason } => Some(*reason),
            _ => None,
        }
    }
    pub const fn is_retry_expired(&self) -> bool {
        matches!(
            self,
            Self::Retry {
                reason: RetryError::Expired | RetryError::InvalidToken
            }
        )
    }
    pub const fn is_storage_full(&self) -> bool {
        matches!(
            self,
            Self::StorageFull
                | Self::Rejected {
                    reason: RejectionReason::StorageCapacity
                }
        )
    }
}
