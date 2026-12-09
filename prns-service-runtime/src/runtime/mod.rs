//! The runtime's owner: it opens local data, starts and stops hosts, and
//! closes everything.
mod error;
mod lifecycle;
mod network;
mod options;
mod state;
mod status;
#[cfg(test)]
mod tests;

pub use error::{
    CleanupFailure, CloseError, LocalUnavailable, NetworkError, NetworkUnavailable, OpenError,
    StartNetworkingError, StopNetworkingError,
};
#[cfg(feature = "archive")]
pub use options::GroupArchive;
#[cfg(feature = "connections")]
pub use options::SavedConnections;
pub use options::{
    AnnouncePolicy, CarrierOptions, InvalidOptions, NetworkStart, Networking, OpenMode,
    RuntimeOptions, StartupRecovery,
};
pub use state::NetworkChange;
pub use status::{
    CleanupRetry, IdentityDiagnostic, LocalStatus, NetworkGeneration, NetworkStatus, RuntimeStatus,
};

use crate::groups::{self, network::announcements};
use crate::worker::Observers;
#[cfg(feature = "connections")]
use prns_host_runtime::connections::BindingClient;
use prns_host_runtime::owner::HostClient;
use prns_identities::{announces::IdentityAnnounceClient, api::IdentityCatalogClient};
use prns_identities_core::IdentityReference;
use state::{LocalState, Owner, Shared, State};
use std::{path::Path, sync::Arc};
use tokio::sync::watch;

/// Names the threads of the runtime's executor.
const EXECUTOR_THREAD_NAME: &str = "prns-service-runtime-executor";
/// The executor runs the group runners and host effects. One worker thread
/// keeps them off the caller's threads without competing with the host.
const EXECUTOR_WORKERS: usize = 1;
/// Opening local data is the only blocking task.
const EXECUTOR_BLOCKING_THREADS: usize = 1;

/// The only owner of the identity catalog, the group service and the host
/// they run on. Clients it hands out never keep these alive or stop them.
///
/// Dropping the runtime asks it to close, as [`ServiceRuntime::close`] does,
/// without waiting.
pub struct ServiceRuntime {
    shared: Arc<Shared>,
}
impl ServiceRuntime {
    /// Start opening `path` on the runtime's own thread and return at once.
    /// [`ServiceRuntime::ready`] says whether local data opened. With
    /// [`Networking::Start`] the host starts once local data is open.
    ///
    /// The runtime needs no async runtime from the caller.
    pub fn open(
        path: impl AsRef<Path>,
        mode: OpenMode,
        networking: Networking,
        options: RuntimeOptions,
    ) -> Result<Self, OpenError> {
        let worker = options.checked().map_err(OpenError::InvalidOptions)?;
        let path = std::path::absolute(path).map_err(OpenError::Path)?;
        let observers = Observers::default();
        let shared = Arc::new(Shared::new(observers.clone()));
        match networking {
            Networking::Offline => {}
            Networking::Start(start) => {
                shared.request_start(start).map_err(OpenError::Networking)?;
            }
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(EXECUTOR_WORKERS)
            .max_blocking_threads(EXECUTOR_BLOCKING_THREADS)
            .thread_name(EXECUTOR_THREAD_NAME)
            .enable_all()
            .build()
            .map_err(OpenError::AsyncRuntime)?;
        let executor = runtime.handle().clone();
        let network = network::Network::new(
            executor.clone(),
            #[cfg(feature = "connections")]
            options.connections,
        );
        let lifecycle = lifecycle::run(
            shared.clone(),
            lifecycle::Open {
                path,
                mode,
                options: worker,
                observers,
                recovery: options.startup_recovery,
            },
            network,
            executor,
        );
        lifecycle::spawn(shared.clone(), runtime, lifecycle).map_err(OpenError::LifecycleThread)?;
        Ok(Self { shared })
    }

    /// Wait until local data has opened. Networking is separate: see
    /// [`ServiceRuntime::network_ready`]. Dropping this future cancels
    /// nothing.
    pub async fn ready(&self) -> Result<(), LocalUnavailable> {
        let mut state = self.shared.subscribe();
        let opened = state
            .wait_for(|state| !matches!(state.local, LocalState::Opening))
            .await;
        match opened {
            Ok(_) => self.shared.worker().map(drop),
            Err(_) => Err(LocalUnavailable::Closed),
        }
    }

    /// A snapshot of both axes and the latest diagnostics.
    pub fn status(&self) -> RuntimeStatus {
        self.shared.status()
    }

    pub fn identities(&self) -> Result<IdentityCatalogClient, LocalUnavailable> {
        Ok(self.shared.worker()?.identities())
    }

    /// The group client of one identity. It works offline; group sync needs
    /// a host.
    pub fn groups(
        &self,
        identity: IdentityReference,
    ) -> Result<prns_groups::Client, LocalUnavailable> {
        Ok(groups::client(self.shared.worker()?.submission(), identity))
    }

    /// The announce settings and manual announces of one identity.
    pub fn announcements(
        &self,
        identity: IdentityReference,
    ) -> Result<IdentityAnnounceClient, LocalUnavailable> {
        Ok(announcements(self.shared.worker()?.commands(), identity))
    }

    /// Start a host. Each start takes a fresh configuration and embedding;
    /// the change resolves once the group service is attached to the host.
    pub fn start_networking(
        &self,
        start: NetworkStart,
    ) -> Result<NetworkChange, StartNetworkingError> {
        self.shared.request_start(start)
    }

    /// Stop the host. A start the lifecycle has not begun is cancelled. A
    /// second stop joins the first.
    pub fn stop_networking(&self) -> Result<NetworkChange, StopNetworkingError> {
        self.shared.request_stop()
    }

    /// Wait while a host is starting, then report whether it is ready.
    /// Returns an error at once when networking is off, stopping or failed.
    pub async fn network_ready(&self) -> Result<NetworkGeneration, NetworkUnavailable> {
        let mut state = self.shared.subscribe();
        let ready = match state
            .wait_for(|state| state.network_ready().is_some())
            .await
        {
            Ok(state) => state
                .network_ready()
                .unwrap_or(Err(NetworkUnavailable::Offline)),
            Err(_) => Err(NetworkUnavailable::Local(LocalUnavailable::Closed)),
        };
        ready
    }

    /// A client of the running host. Its admission closes when networking
    /// stops or the runtime closes.
    pub fn host(&self) -> Result<HostClient, NetworkUnavailable> {
        self.shared.host()
    }

    /// The saved-connection binding of the running host. It can observe and
    /// retry; it cannot unbind.
    #[cfg(feature = "connections")]
    pub fn connection_binding(&self) -> Result<BindingClient, NetworkUnavailable> {
        self.shared.binding()
    }

    /// Ask the runtime to close and return the result's handle. Clients are
    /// refused at once; the storage worker drains its accepted jobs before
    /// the host stops. After [`CloseError::CleanupFailed`], calling `close`
    /// again retries.
    pub fn close(&self) -> CloseCompletion {
        self.shared.request_close(Owner::Held);
        CloseCompletion {
            state: self.shared.subscribe(),
        }
    }
}
impl Drop for ServiceRuntime {
    fn drop(&mut self) {
        self.shared.request_close(Owner::Dropped);
    }
}

/// The result of a close. Dropping it cancels nothing.
#[derive(Clone)]
pub struct CloseCompletion {
    state: watch::Receiver<State>,
}
impl CloseCompletion {
    /// Wait until the close has finished, or has failed.
    pub async fn wait(&self) -> Result<(), CloseError> {
        let mut state = self.state.clone();
        loop {
            let result = state.borrow_and_update().local.close_result();
            if let Some(result) = result {
                return result;
            }
            if state.changed().await.is_err() {
                return Err(CloseError::CleanupAbandoned {
                    cause: Arc::new(CleanupFailure::LifecyclePanicked),
                });
            }
        }
    }
}
