//! The runtime's status as foreign records.
use crate::error::{ServiceCleanupFailure, ServiceNetworkFailure, ServiceOpenFailure};
use crate::identity_core::{ApiError, IdentityReference};
use prns_service_runtime as runtime;

/// Whether the caller can retry a failed cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceCleanupRetry {
    /// Calling `shutdown()` (or `stopNetworking()`, for networking) again
    /// retries it.
    Available,
    /// No retry can make progress; only ending the process releases what the
    /// runtime held for certain.
    Abandoned,
}

/// The state of local data: the identity catalog and the group service.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceLocalStatus {
    Opening,
    Ready,
    /// Clients are refused while the storage worker drains and the host stops.
    Closing,
    /// Everything the runtime held was released.
    Closed,
    /// Local data did not open. The runtime holds nothing.
    Failed {
        cause: ServiceOpenFailure,
    },
    Unresolved {
        cause: ServiceCleanupFailure,
        retry: ServiceCleanupRetry,
    },
}

/// The state of networking. Local data stays usable in every network state.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceNetworkStatus {
    Offline,
    Starting {
        generation: u64,
    },
    /// The host is running and the group service is attached. This does not
    /// mean any peer is reachable.
    Ready {
        generation: u64,
    },
    Stopping {
        generation: u64,
    },
    /// No host is running; networking can start again.
    Failed {
        generation: u64,
        cause: ServiceNetworkFailure,
    },
    /// The host or the saved connections could not be released.
    Unresolved {
        generation: u64,
        cause: ServiceNetworkFailure,
        retry: ServiceCleanupRetry,
    },
}

/// The latest failure the identity catalog recorded. It can be older than the
/// current state.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ServiceIdentityDiagnostic {
    /// The identity the failure belongs to, if it belongs to one.
    pub identity: Option<IdentityReference>,
    pub error: ApiError,
}

/// A snapshot of local data, networking and the latest diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ServiceRuntimeStatus {
    pub local: ServiceLocalStatus,
    pub network: ServiceNetworkStatus,
    /// The latest failure of the background announces. It is cleared when an
    /// announce goes out or a host is attached.
    pub announcement_failure: Option<ApiError>,
    pub latest_identity_diagnostic: Option<ServiceIdentityDiagnostic>,
}

impl From<runtime::CleanupRetry> for ServiceCleanupRetry {
    fn from(retry: runtime::CleanupRetry) -> Self {
        match retry {
            runtime::CleanupRetry::Available => Self::Available,
            runtime::CleanupRetry::Abandoned => Self::Abandoned,
        }
    }
}

impl From<runtime::LocalStatus> for ServiceLocalStatus {
    fn from(status: runtime::LocalStatus) -> Self {
        match status {
            runtime::LocalStatus::Opening => Self::Opening,
            runtime::LocalStatus::Ready => Self::Ready,
            runtime::LocalStatus::Closing => Self::Closing,
            runtime::LocalStatus::Closed => Self::Closed,
            runtime::LocalStatus::Failed { cause } => Self::Failed {
                cause: cause.as_ref().into(),
            },
            runtime::LocalStatus::Unresolved { cause, retry } => Self::Unresolved {
                cause: cause.as_ref().into(),
                retry: retry.into(),
            },
        }
    }
}

impl From<runtime::NetworkStatus> for ServiceNetworkStatus {
    fn from(status: runtime::NetworkStatus) -> Self {
        match status {
            runtime::NetworkStatus::Offline => Self::Offline,
            runtime::NetworkStatus::Starting { generation } => Self::Starting {
                generation: generation.get(),
            },
            runtime::NetworkStatus::Ready { generation } => Self::Ready {
                generation: generation.get(),
            },
            runtime::NetworkStatus::Stopping { generation } => Self::Stopping {
                generation: generation.get(),
            },
            runtime::NetworkStatus::Failed { generation, cause } => Self::Failed {
                generation: generation.get(),
                cause: cause.as_ref().into(),
            },
            runtime::NetworkStatus::Unresolved {
                generation,
                cause,
                retry,
            } => Self::Unresolved {
                generation: generation.get(),
                cause: cause.as_ref().into(),
                retry: retry.into(),
            },
        }
    }
}

impl From<runtime::RuntimeStatus> for ServiceRuntimeStatus {
    fn from(status: runtime::RuntimeStatus) -> Self {
        Self {
            local: status.local.into(),
            network: status.network.into(),
            announcement_failure: status.announcement_failure,
            latest_identity_diagnostic: status.latest_identity_diagnostic.map(|diagnostic| {
                ServiceIdentityDiagnostic {
                    identity: diagnostic.identity,
                    error: diagnostic.api_error(),
                }
            }),
        }
    }
}
