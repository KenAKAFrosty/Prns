//! The foreign objects: the runtime, one network start, and the handles of a
//! close and of a network change.
use crate::error::{identity_error, ServiceRuntimeError};
use crate::options::{ServiceOpenMode, ServiceRuntimeOptions};
use crate::status::ServiceRuntimeStatus;
use crate::{group, host, identity, identity_core};
use prns_service_runtime as runtime;
use std::sync::{Arc, Mutex, PoisonError};

/// One host start: a checked host configuration and how the host is embedded.
/// The runtime takes it the first time it is passed to `open` or
/// `startNetworking`, even when it refuses the call; passing it again returns
/// `NetworkStartUsed`.
#[derive(uniffi::Object)]
pub struct ServiceNetworkStart {
    start: Mutex<Option<runtime::NetworkStart>>,
}
impl ServiceNetworkStart {
    /// A start with an embedding the caller built in Rust, for example with
    /// platform interface preparation or its own event callback.
    pub fn from_start(start: runtime::NetworkStart) -> Self {
        Self {
            start: Mutex::new(Some(start)),
        }
    }

    fn take(&self) -> Result<runtime::NetworkStart, ServiceRuntimeError> {
        self.start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(ServiceRuntimeError::NetworkStartUsed)
    }
}
#[uniffi::export]
impl ServiceNetworkStart {
    /// Check `host` and pair it with the default embedding. Only malformed
    /// host input fails here, as the host's own `BindingError`.
    #[uniffi::constructor]
    pub fn new(host: host::transport::HostConfig) -> Result<Self, host::transport::BindingError> {
        Ok(Self::from_start(runtime::NetworkStart {
            host: host.try_into()?,
            embedding: runtime::HostEmbedding::default(),
        }))
    }
}

/// The identity catalog's service ID for groups. Group operations that change
/// state need the identity to carry it (`addService`) and to be enabled.
#[uniffi::export]
pub fn group_service() -> identity_core::ServiceId {
    runtime::GROUP_SERVICE
}

/// Whether networking starts as soon as local data is open.
#[derive(uniffi::Enum)]
pub enum ServiceNetworking {
    /// Open local data only.
    Offline,
    /// Start this host once local data is open.
    Start { start: Arc<ServiceNetworkStart> },
}

/// Runs the identity catalog and the group service on one storage worker, and
/// starts and stops a host for them. Releasing it asks it to close, as
/// `shutdown()` does, without waiting.
#[derive(uniffi::Object)]
pub struct ServiceRuntime {
    runtime: runtime::ServiceRuntime,
}
impl ServiceRuntime {
    /// Wrap a runtime the caller opened in Rust.
    pub fn from_runtime(runtime: runtime::ServiceRuntime) -> Self {
        Self { runtime }
    }
}
#[uniffi::export]
impl ServiceRuntime {
    /// Check the options and start opening `path` on the runtime's own thread.
    /// Returns before local data is open; `ready()` waits for it.
    #[uniffi::constructor]
    pub fn open(
        path: String,
        mode: ServiceOpenMode,
        networking: ServiceNetworking,
        options: ServiceRuntimeOptions,
    ) -> Result<Self, ServiceRuntimeError> {
        let options = options.native()?;
        let networking = match networking {
            ServiceNetworking::Offline => runtime::Networking::Offline,
            ServiceNetworking::Start { start } => runtime::Networking::Start(start.take()?),
        };
        Ok(Self::from_runtime(runtime::ServiceRuntime::open(
            path,
            mode.into(),
            networking,
            options,
        )?))
    }

    /// Wait until local data has opened. Dropping the wait cancels nothing.
    pub async fn ready(&self) -> Result<(), ServiceRuntimeError> {
        Ok(self.runtime.ready().await?)
    }

    pub fn status(&self) -> ServiceRuntimeStatus {
        self.runtime.status().into()
    }

    pub fn identities(
        &self,
    ) -> Result<Arc<identity::api::IdentityCatalogClient>, ServiceRuntimeError> {
        Ok(Arc::new(self.runtime.identities()?))
    }

    /// The group client of one identity. An unavailable runtime is reported
    /// as an identity error: `Runtime(storageNotReady)` while opening or after
    /// a failed open, `Closing` while closing, `Submission(closed)` once
    /// closed. `status()` has the cause.
    pub fn groups(
        &self,
        identity: identity_core::IdentityReference,
    ) -> Result<Arc<group::Client>, identity_core::ApiError> {
        self.runtime
            .groups(identity)
            .map(Arc::new)
            .map_err(identity_error)
    }

    /// The announce settings and manual announces of one identity. Errors as
    /// for `groups`.
    pub fn announcements(
        &self,
        identity: identity_core::IdentityReference,
    ) -> Result<Arc<identity::announces::IdentityAnnounceClient>, identity_core::ApiError> {
        self.runtime
            .announcements(identity)
            .map(Arc::new)
            .map_err(identity_error)
    }

    /// Start a host. The change resolves once the group service is attached.
    pub fn start_networking(
        &self,
        start: Arc<ServiceNetworkStart>,
    ) -> Result<Arc<ServiceRuntimeNetworkChange>, ServiceRuntimeError> {
        let change = self.runtime.start_networking(start.take()?)?;
        Ok(Arc::new(ServiceRuntimeNetworkChange { change }))
    }

    /// Stop the host. Local data stays open.
    pub fn stop_networking(&self) -> Result<Arc<ServiceRuntimeNetworkChange>, ServiceRuntimeError> {
        let change = self.runtime.stop_networking()?;
        Ok(Arc::new(ServiceRuntimeNetworkChange { change }))
    }

    /// Wait while a host is starting, then return its generation if it is
    /// ready.
    pub async fn network_ready(&self) -> Result<u64, ServiceRuntimeError> {
        Ok(self.runtime.network_ready().await?.get())
    }

    /// A client of the running host. It stops working when networking stops
    /// or the runtime closes.
    pub fn host(&self) -> Result<Arc<host::HostClientHandle>, ServiceRuntimeError> {
        Ok(host::HostClientHandle::borrow(self.runtime.host()?))
    }

    /// Ask the runtime to close. Clients are refused at once.
    // Named `shutdown` because generated Kotlin classes already have `close`.
    pub fn shutdown(&self) -> Arc<ServiceRuntimeClose> {
        Arc::new(ServiceRuntimeClose {
            completion: self.runtime.close(),
        })
    }
}
#[cfg(feature = "connections")]
#[uniffi::export]
impl ServiceRuntime {
    /// The saved-connection binding of the running host. It can observe and
    /// retry; it cannot unbind.
    pub fn connection_binding(
        &self,
    ) -> Result<Arc<host::ConnectionBindingClient>, ServiceRuntimeError> {
        Ok(host::ConnectionBindingClient::borrow(
            self.runtime.connection_binding()?,
        ))
    }
}

/// The result of a close. Releasing it cancels nothing.
#[derive(uniffi::Object)]
pub struct ServiceRuntimeClose {
    completion: runtime::CloseCompletion,
}
#[uniffi::export]
impl ServiceRuntimeClose {
    /// Wait until the close has finished or failed.
    pub async fn wait(&self) -> Result<(), ServiceRuntimeError> {
        Ok(self.completion.wait().await?)
    }
}

/// One network start or stop. Releasing it cancels nothing.
#[derive(uniffi::Object)]
pub struct ServiceRuntimeNetworkChange {
    change: runtime::NetworkChange,
}
#[uniffi::export]
impl ServiceRuntimeNetworkChange {
    /// The generation of the host this change starts or stops.
    pub fn generation(&self) -> u64 {
        self.change.generation().get()
    }

    /// Wait until the change has finished or failed.
    pub async fn wait(&self) -> Result<(), ServiceRuntimeError> {
        self.change
            .wait()
            .await
            .map_err(|cause| ServiceRuntimeError::Network {
                cause: cause.as_ref().into(),
            })
    }
}
