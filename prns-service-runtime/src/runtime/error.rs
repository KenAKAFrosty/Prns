//! The runtime's errors. Each keeps its cause; the bindings flatten them.
use super::options::InvalidOptions;
use super::status::NetworkGeneration;
use crate::worker::{CatalogError, WorkerStartError};
use crate::GroupServiceError;
use prns_host_runtime::owner::SessionError;
use prns_identities_core::ApiError;
use std::sync::Arc;

/// Why the runtime did not open, or why local data failed to open.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("the options are invalid")]
    InvalidOptions(#[source] InvalidOptions),
    #[error("the initial network start was refused")]
    Networking(#[source] StartNetworkingError),
    #[error("the runtime path cannot be made absolute")]
    Path(#[source] std::io::Error),
    #[error("the async runtime could not be built")]
    AsyncRuntime(#[source] std::io::Error),
    #[error("the lifecycle thread could not be started")]
    LifecycleThread(#[source] std::io::Error),
    #[error("the storage worker thread could not be started")]
    CatalogThread(#[source] std::io::Error),
    #[error("local data could not be opened")]
    Catalog(#[source] CatalogError),
    #[error("the storage worker panicked while opening")]
    CatalogPanicked,
    #[error("the identity runtime would not hold activation while offline")]
    Suspend(#[source] NetworkError),
}
impl From<WorkerStartError> for OpenError {
    fn from(error: WorkerStartError) -> Self {
        match error {
            WorkerStartError::Spawn(error) => Self::CatalogThread(error),
            WorkerStartError::Catalog(error) => Self::Catalog(error),
            WorkerStartError::Panicked => Self::CatalogPanicked,
        }
    }
}

/// Why cleanup did not finish.
#[derive(Debug, thiserror::Error)]
pub enum CleanupFailure {
    #[error("the lifecycle thread panicked; its host and tasks were left running")]
    LifecyclePanicked,
    #[error("opening local data panicked")]
    OpenPanicked,
    #[error("the storage worker failed")]
    Catalog(#[source] Arc<CatalogError>),
    #[error("the storage worker panicked")]
    CatalogPanicked,
    #[error("the storage worker was closed from its own thread")]
    CatalogReentrant,
    #[error("networking could not be released")]
    Network(#[source] Arc<NetworkError>),
}

/// Why a close did not finish. Earlier failures stay in
/// [`ServiceRuntime::status`](crate::ServiceRuntime::status).
#[derive(Clone, Debug, thiserror::Error)]
pub enum CloseError {
    /// Calling `close` again retries the cleanup.
    #[error("cleanup failed; closing again retries it")]
    CleanupFailed {
        #[source]
        cause: Arc<CleanupFailure>,
    },
    /// No retry can make progress. The runtime cannot show that its storage
    /// and host were released, so the directory must not be opened again in
    /// this process. Ending the process releases them.
    #[error("cleanup cannot finish; end the process to release what the runtime held")]
    CleanupAbandoned {
        #[source]
        cause: Arc<CleanupFailure>,
    },
}

/// Why a network start or stop failed.
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    #[error("the host did not start: {0:?}")]
    HostStart(SessionError),
    /// The host may be running, but the runtime holds nothing that can stop it.
    #[error("the host's start had no answer; it may still be running: {0:?}")]
    HostOwnershipUnknown(SessionError),
    #[error("the host could not be stopped: {0:?}")]
    HostStop(SessionError),
    #[cfg(feature = "connections")]
    #[error("the saved connections could not be bound to the host")]
    ConnectionsBind(#[source] prns_host_runtime::connections::Error),
    #[cfg(feature = "connections")]
    #[error("the saved connections did not unbind from the host")]
    ConnectionsUnbind(#[source] prns_host_runtime::connections::Error),
    #[error("the group service could not attach the host")]
    Attach(#[source] GroupServiceError),
    #[error("the group service could not detach the host")]
    Detach(#[source] GroupServiceError),
    #[error("the identity runtime would not suspend activation")]
    Suspend(#[source] ApiError),
    #[error("the identity runtime would not resume activation")]
    Resume(#[source] ApiError),
    #[error("recovering the current identities failed")]
    Recovery(#[source] ApiError),
    #[error("the storage worker queue stayed full until the deadline")]
    WorkerBusy,
    #[error("the storage worker stopped before answering")]
    WorkerStopped,
    #[error("a stop request replaced this start")]
    Superseded,
    #[error("the runtime closed before the change finished")]
    Closing,
    #[error("local data did not open")]
    LocalUnavailable,
    #[error("the lifecycle thread panicked")]
    LifecyclePanicked,
}

/// Why local data is not usable.
#[derive(Clone, Debug, thiserror::Error)]
pub enum LocalUnavailable {
    #[error("local data is still opening")]
    Opening,
    #[error("local data did not open")]
    Failed(#[source] Arc<OpenError>),
    #[error("the runtime is closing")]
    Closing,
    #[error("the runtime is closed")]
    Closed,
    #[error("the runtime's cleanup did not finish")]
    Unresolved(#[source] Arc<CleanupFailure>),
}

/// Why networking is not ready.
#[derive(Clone, Debug, thiserror::Error)]
pub enum NetworkUnavailable {
    #[error("networking is off")]
    Offline,
    #[error("host {generation} is still starting")]
    Starting { generation: NetworkGeneration },
    #[error("host {generation} is stopping")]
    Stopping { generation: NetworkGeneration },
    #[error("host {generation} failed")]
    Failed {
        generation: NetworkGeneration,
        #[source]
        cause: Arc<NetworkError>,
    },
    #[error("host {generation} could not be released")]
    Unresolved {
        generation: NetworkGeneration,
        #[source]
        cause: Arc<NetworkError>,
    },
    #[error(transparent)]
    Local(LocalUnavailable),
    #[cfg(feature = "connections")]
    #[error("the runtime has no saved connections to bind")]
    NoSavedConnections,
}

/// Why `start_networking` refused a start. The refused configuration is
/// dropped.
#[derive(Debug, thiserror::Error)]
pub enum StartNetworkingError {
    #[error("host {generation} is already starting or running")]
    NetworkAlreadyStarted { generation: NetworkGeneration },
    #[error("host {generation} is still stopping")]
    Stopping { generation: NetworkGeneration },
    #[error("host {generation} could not be released")]
    Unresolved {
        generation: NetworkGeneration,
        #[source]
        cause: Arc<NetworkError>,
    },
    #[error("the embedding asks for application events by callback but has none")]
    EmbeddingCallbackMissing,
    #[error("every network generation number is used")]
    GenerationsExhausted,
    #[error(transparent)]
    Local(LocalUnavailable),
}

/// Why `stop_networking` refused a stop.
#[derive(Debug, thiserror::Error)]
pub enum StopNetworkingError {
    #[error("host {generation} could not be released, and no retry can")]
    Unresolved {
        generation: NetworkGeneration,
        #[source]
        cause: Arc<NetworkError>,
    },
    #[error(transparent)]
    Local(LocalUnavailable),
}
