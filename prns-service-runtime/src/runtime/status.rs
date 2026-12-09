//! What [`ServiceRuntime::status`](crate::ServiceRuntime::status) reports.
//! Local data and networking each have one state; the status is a snapshot of
//! both.
use super::error::{CleanupFailure, NetworkError, OpenError};
use crate::GroupServiceError;
use prns_identities::owned;
use prns_identities_core::{ApiError, IdentityReference};
use std::{fmt, sync::Arc};

/// The number of a host the runtime started. Each start gets the next number;
/// it is not stored and restarts at 1 when the runtime opens again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetworkGeneration(u64);
impl NetworkGeneration {
    pub(super) const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}
impl fmt::Display for NetworkGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Whether the caller can retry a failed cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupRetry {
    /// Calling `close` (or `stop_networking`, for networking) again retries it.
    Available,
    /// No retry can make progress. The runtime cannot show that what it held
    /// was released; only ending the process releases it for certain.
    Abandoned,
}

/// The state of local data: the identity catalog and the group service.
#[derive(Clone, Debug)]
pub enum LocalStatus {
    Opening,
    Ready,
    /// A close was requested. Clients are refused while the storage worker
    /// drains and the host stops.
    Closing,
    /// Everything the runtime held was released.
    Closed,
    /// Local data did not open. The runtime holds nothing; `close` succeeds.
    Failed {
        cause: Arc<OpenError>,
    },
    /// Cleanup did not finish.
    Unresolved {
        cause: Arc<CleanupFailure>,
        retry: CleanupRetry,
    },
}

/// The state of networking. Local data stays usable in every network state.
#[derive(Clone, Debug)]
pub enum NetworkStatus {
    /// No host is running.
    Offline,
    Starting {
        generation: NetworkGeneration,
    },
    /// The host is running and the group service is attached to it. This does
    /// not mean any peer is reachable.
    Ready {
        generation: NetworkGeneration,
    },
    Stopping {
        generation: NetworkGeneration,
    },
    /// The start failed, or the host reported an error as it stopped. No host
    /// is running; networking can start again.
    Failed {
        generation: NetworkGeneration,
        cause: Arc<NetworkError>,
    },
    /// The host or the saved connections could not be released.
    Unresolved {
        generation: NetworkGeneration,
        cause: Arc<NetworkError>,
        retry: CleanupRetry,
    },
}

/// The latest failure the identity catalog recorded. It can be older than the
/// current state and says nothing about whether cleanup finished.
#[derive(Clone, Debug)]
pub struct IdentityDiagnostic {
    /// The identity the failure belongs to, or `None` when it is not tied to
    /// one identity.
    pub identity: Option<IdentityReference>,
    pub error: Arc<owned::Error<GroupServiceError>>,
}
impl IdentityDiagnostic {
    /// The error identity clients receive for this failure.
    pub fn api_error(&self) -> ApiError {
        self.error.api_error(GroupServiceError::service_failure)
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeStatus {
    pub local: LocalStatus,
    pub network: NetworkStatus,
    /// The latest failure of the background announces. It is cleared when an
    /// announce goes out or a host is attached.
    pub announcement_failure: Option<ApiError>,
    pub latest_identity_diagnostic: Option<IdentityDiagnostic>,
}
