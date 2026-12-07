//! The flat projection of the runtime's errors. Every variant keeps its kind;
//! causes that have no portable type keep a bounded text `detail`.
use crate::identity_core::{ApiError, RuntimeFailure, ServiceFailure, SubmissionFailure};
use prns_service_runtime as runtime;
use runtime::{
    CatalogError, CleanupFailure, CloseError, InvalidOptions, LocalUnavailable, NetworkError,
    NetworkUnavailable, OpenError, StartNetworkingError, StopNetworkingError,
};

/// The longest `detail` text, in bytes. Longer text is cut at a character
/// boundary.
pub const MAX_DETAIL_BYTES: usize = 1024;

/// The error's message and each cause's message, joined by ": ".
pub(crate) fn detail(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        if text.len() >= MAX_DETAIL_BYTES {
            break;
        }
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    if text.len() > MAX_DETAIL_BYTES {
        let mut end = MAX_DETAIL_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Which option was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceOption {
    /// The queue capacity or the identity budget.
    Identities,
    /// The per-identity or total cache size.
    Caches,
    /// The group client, retention, catalog, archive or validation cache.
    Groups,
    /// The carrier options or the sync policy.
    Carrier,
    AnnounceInterval,
}

/// Which system resource the runtime could not get.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceIoOperation {
    /// Making the path absolute.
    Path,
    /// Building the runtime's executor.
    AsyncRuntime,
    /// Starting the lifecycle thread.
    LifecycleThread,
    /// Starting the storage worker thread.
    CatalogThread,
}

/// Why local data did not open.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceOpenFailure {
    InvalidOptions {
        option: ServiceOption,
        detail: String,
    },
    /// The initial network start was refused.
    Networking {
        detail: String,
    },
    Io {
        operation: ServiceIoOperation,
        code: Option<i32>,
        detail: String,
    },
    /// The runtime directory is unusable.
    Directory {
        detail: String,
    },
    /// The identity catalog did not open.
    Identity {
        error: ApiError,
        detail: String,
    },
    CatalogPanicked,
    /// The identity runtime would not hold activation while offline.
    Suspend {
        cause: ServiceNetworkFailure,
    },
}

/// Why cleanup did not finish.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceCleanupFailure {
    /// The lifecycle thread panicked; its host and tasks were left running.
    LifecyclePanicked,
    OpenPanicked,
    Directory {
        detail: String,
    },
    Identity {
        error: ApiError,
        detail: String,
    },
    CatalogPanicked,
    CatalogReentrant,
    Network {
        cause: ServiceNetworkFailure,
    },
}

/// Why a network start or stop failed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceNetworkFailure {
    HostStart {
        detail: String,
    },
    /// The host may still be running, and nothing the runtime holds can stop it.
    HostOwnershipUnknown {
        detail: String,
    },
    HostStop {
        detail: String,
    },
    #[cfg(feature = "connections")]
    ConnectionsBind {
        detail: String,
    },
    #[cfg(feature = "connections")]
    ConnectionsUnbind {
        detail: String,
    },
    Attach {
        failure: ServiceFailure,
        detail: String,
    },
    Detach {
        failure: ServiceFailure,
        detail: String,
    },
    Suspend {
        error: ApiError,
    },
    Resume {
        error: ApiError,
    },
    Recovery {
        error: ApiError,
    },
    /// The storage worker queue stayed full until the deadline.
    WorkerBusy,
    WorkerStopped,
    /// A stop request replaced this start.
    Superseded,
    /// The runtime closed before the change finished.
    Closing,
    /// Local data did not open.
    LocalUnavailable,
    LifecyclePanicked,
}

/// What every runtime method reports. Network generations are the numbers in
/// [`crate::ServiceNetworkStatus`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum ServiceRuntimeError {
    /// Local data did not open, or the options were refused before anything
    /// was touched.
    #[error("local data did not open: {cause:?}")]
    OpenFailed { cause: ServiceOpenFailure },
    /// This network start was already given to the runtime. Build another.
    #[error("the network start was already used")]
    NetworkStartUsed,
    #[error("local data is still opening")]
    Opening,
    #[error("the runtime is closing")]
    Closing,
    #[error("the runtime is closed")]
    Closed,
    /// An earlier close did not finish. See `status()`.
    #[error("the runtime's cleanup did not finish: {cause:?}")]
    CleanupUnresolved { cause: ServiceCleanupFailure },
    #[error("networking is off")]
    Offline,
    #[error("host {generation} is still starting")]
    NetworkStarting { generation: u64 },
    #[error("host {generation} is stopping")]
    NetworkStopping { generation: u64 },
    #[error("host {generation} failed: {cause:?}")]
    NetworkFailed {
        generation: u64,
        cause: ServiceNetworkFailure,
    },
    /// The host or the saved connections could not be released.
    #[error("host {generation} could not be released: {cause:?}")]
    NetworkUnresolved {
        generation: u64,
        cause: ServiceNetworkFailure,
    },
    #[cfg(feature = "connections")]
    #[error("the runtime has no saved connections")]
    NoSavedConnections,
    /// The start was refused; it is used up.
    #[error("host {generation} is already starting or running")]
    NetworkAlreadyStarted { generation: u64 },
    #[error("the embedding asks for application events by callback but has none")]
    EmbeddingCallbackMissing,
    #[error("every network generation number is used")]
    GenerationsExhausted,
    /// The network change did not finish.
    #[error("the network change failed: {cause:?}")]
    Network { cause: ServiceNetworkFailure },
    /// Calling `shutdown()` again retries the cleanup.
    #[error("cleanup failed; shutting down again retries it: {cause:?}")]
    CleanupFailed { cause: ServiceCleanupFailure },
    /// No retry can make progress. Do not open the directory again in this
    /// process; ending the process releases what the runtime held.
    #[error("cleanup cannot finish: {cause:?}")]
    CleanupAbandoned { cause: ServiceCleanupFailure },
}

impl From<&InvalidOptions> for ServiceOption {
    fn from(error: &InvalidOptions) -> Self {
        match error {
            InvalidOptions::Identities => Self::Identities,
            InvalidOptions::Caches => Self::Caches,
            InvalidOptions::Groups(_) => Self::Groups,
            InvalidOptions::Carrier(_) => Self::Carrier,
            InvalidOptions::AnnounceInterval => Self::AnnounceInterval,
        }
    }
}

impl ServiceRuntimeError {
    /// An option the bindings could not convert to the runtime's type.
    pub(crate) fn invalid(option: ServiceOption, detail: String) -> Self {
        Self::OpenFailed {
            cause: ServiceOpenFailure::InvalidOptions { option, detail },
        }
    }
}

impl From<OpenError> for ServiceRuntimeError {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Networking(error) => error.into(),
            error @ (OpenError::InvalidOptions(_)
            | OpenError::Path(_)
            | OpenError::AsyncRuntime(_)
            | OpenError::LifecycleThread(_)
            | OpenError::CatalogThread(_)
            | OpenError::Catalog(_)
            | OpenError::CatalogPanicked
            | OpenError::Suspend(_)) => Self::OpenFailed {
                cause: (&error).into(),
            },
        }
    }
}

fn io(operation: ServiceIoOperation, error: &std::io::Error) -> ServiceOpenFailure {
    ServiceOpenFailure::Io {
        operation,
        code: error.raw_os_error(),
        detail: detail(error),
    }
}

impl From<&OpenError> for ServiceOpenFailure {
    fn from(error: &OpenError) -> Self {
        match error {
            OpenError::InvalidOptions(cause) => Self::InvalidOptions {
                option: cause.into(),
                detail: detail(cause),
            },
            OpenError::Networking(cause) => Self::Networking {
                detail: detail(cause),
            },
            OpenError::Path(cause) => io(ServiceIoOperation::Path, cause),
            OpenError::AsyncRuntime(cause) => io(ServiceIoOperation::AsyncRuntime, cause),
            OpenError::LifecycleThread(cause) => io(ServiceIoOperation::LifecycleThread, cause),
            OpenError::CatalogThread(cause) => io(ServiceIoOperation::CatalogThread, cause),
            OpenError::Catalog(CatalogError::Directory(cause)) => Self::Directory {
                detail: detail(cause),
            },
            OpenError::Catalog(CatalogError::Identity(cause)) => Self::Identity {
                error: cause.api_error(runtime::GroupServiceError::service_failure),
                detail: detail(cause),
            },
            OpenError::CatalogPanicked => Self::CatalogPanicked,
            OpenError::Suspend(cause) => Self::Suspend {
                cause: cause.into(),
            },
        }
    }
}

impl From<&CleanupFailure> for ServiceCleanupFailure {
    fn from(error: &CleanupFailure) -> Self {
        match error {
            CleanupFailure::LifecyclePanicked => Self::LifecyclePanicked,
            CleanupFailure::OpenPanicked => Self::OpenPanicked,
            CleanupFailure::Catalog(cause) => match cause.as_ref() {
                CatalogError::Directory(cause) => Self::Directory {
                    detail: detail(cause),
                },
                CatalogError::Identity(cause) => Self::Identity {
                    error: cause.api_error(runtime::GroupServiceError::service_failure),
                    detail: detail(cause),
                },
            },
            CleanupFailure::CatalogPanicked => Self::CatalogPanicked,
            CleanupFailure::CatalogReentrant => Self::CatalogReentrant,
            CleanupFailure::Network(cause) => Self::Network {
                cause: cause.as_ref().into(),
            },
        }
    }
}

impl From<&NetworkError> for ServiceNetworkFailure {
    fn from(error: &NetworkError) -> Self {
        match error {
            NetworkError::HostStart(_) => Self::HostStart {
                detail: detail(error),
            },
            NetworkError::HostOwnershipUnknown(_) => Self::HostOwnershipUnknown {
                detail: detail(error),
            },
            NetworkError::HostStop(_) => Self::HostStop {
                detail: detail(error),
            },
            #[cfg(feature = "connections")]
            NetworkError::ConnectionsBind(_) => Self::ConnectionsBind {
                detail: detail(error),
            },
            #[cfg(feature = "connections")]
            NetworkError::ConnectionsUnbind(_) => Self::ConnectionsUnbind {
                detail: detail(error),
            },
            NetworkError::Attach(cause) => Self::Attach {
                failure: cause.service_failure(),
                detail: detail(error),
            },
            NetworkError::Detach(cause) => Self::Detach {
                failure: cause.service_failure(),
                detail: detail(error),
            },
            NetworkError::Suspend(cause) => Self::Suspend { error: *cause },
            NetworkError::Resume(cause) => Self::Resume { error: *cause },
            NetworkError::Recovery(cause) => Self::Recovery { error: *cause },
            NetworkError::WorkerBusy => Self::WorkerBusy,
            NetworkError::WorkerStopped => Self::WorkerStopped,
            NetworkError::Superseded => Self::Superseded,
            NetworkError::Closing => Self::Closing,
            NetworkError::LocalUnavailable => Self::LocalUnavailable,
            NetworkError::LifecyclePanicked => Self::LifecyclePanicked,
        }
    }
}

impl From<LocalUnavailable> for ServiceRuntimeError {
    fn from(error: LocalUnavailable) -> Self {
        match error {
            LocalUnavailable::Opening => Self::Opening,
            LocalUnavailable::Failed(cause) => Self::OpenFailed {
                cause: cause.as_ref().into(),
            },
            LocalUnavailable::Closing => Self::Closing,
            LocalUnavailable::Closed => Self::Closed,
            LocalUnavailable::Unresolved(cause) => Self::CleanupUnresolved {
                cause: cause.as_ref().into(),
            },
        }
    }
}

impl From<NetworkUnavailable> for ServiceRuntimeError {
    fn from(error: NetworkUnavailable) -> Self {
        match error {
            NetworkUnavailable::Offline => Self::Offline,
            NetworkUnavailable::Starting { generation } => Self::NetworkStarting {
                generation: generation.get(),
            },
            NetworkUnavailable::Stopping { generation } => Self::NetworkStopping {
                generation: generation.get(),
            },
            NetworkUnavailable::Failed { generation, cause } => Self::NetworkFailed {
                generation: generation.get(),
                cause: cause.as_ref().into(),
            },
            NetworkUnavailable::Unresolved { generation, cause } => Self::NetworkUnresolved {
                generation: generation.get(),
                cause: cause.as_ref().into(),
            },
            NetworkUnavailable::Local(error) => error.into(),
            #[cfg(feature = "connections")]
            NetworkUnavailable::NoSavedConnections => Self::NoSavedConnections,
        }
    }
}

impl From<StartNetworkingError> for ServiceRuntimeError {
    fn from(error: StartNetworkingError) -> Self {
        match error {
            StartNetworkingError::NetworkAlreadyStarted { generation } => {
                Self::NetworkAlreadyStarted {
                    generation: generation.get(),
                }
            }
            StartNetworkingError::Stopping { generation } => Self::NetworkStopping {
                generation: generation.get(),
            },
            StartNetworkingError::Unresolved { generation, cause } => Self::NetworkUnresolved {
                generation: generation.get(),
                cause: cause.as_ref().into(),
            },
            StartNetworkingError::EmbeddingCallbackMissing => Self::EmbeddingCallbackMissing,
            StartNetworkingError::GenerationsExhausted => Self::GenerationsExhausted,
            StartNetworkingError::Local(error) => error.into(),
        }
    }
}

impl From<StopNetworkingError> for ServiceRuntimeError {
    fn from(error: StopNetworkingError) -> Self {
        match error {
            StopNetworkingError::Unresolved { generation, cause } => Self::NetworkUnresolved {
                generation: generation.get(),
                cause: cause.as_ref().into(),
            },
            StopNetworkingError::Local(error) => error.into(),
        }
    }
}

impl From<CloseError> for ServiceRuntimeError {
    fn from(error: CloseError) -> Self {
        match error {
            CloseError::CleanupFailed { cause } => Self::CleanupFailed {
                cause: cause.as_ref().into(),
            },
            CloseError::CleanupAbandoned { cause } => Self::CleanupAbandoned {
                cause: cause.as_ref().into(),
            },
        }
    }
}

/// `groups` and `announcements` take an identity reference, whose checked
/// fields report malformed input as an identity error, so those two methods
/// report an unavailable runtime as an identity error too.
pub(crate) fn identity_error(error: LocalUnavailable) -> ApiError {
    match error {
        LocalUnavailable::Opening | LocalUnavailable::Failed(_) => ApiError::Runtime {
            reason: RuntimeFailure::StorageNotReady,
        },
        LocalUnavailable::Closing | LocalUnavailable::Unresolved(_) => ApiError::Closing,
        LocalUnavailable::Closed => ApiError::Submission {
            reason: SubmissionFailure::Closed,
        },
    }
}
