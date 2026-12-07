//! The group service on a host: endpoints, ingress queues and one runner per
//! active identity, all on the runtime's executor.
//!
//! The router is installed in the host embedding before the host starts. Its
//! host client is then attached to the driver, which registers endpoints for
//! each identity that the identity runtime activates.
mod command;
mod driver;
mod effects;
mod routes;

pub(crate) use command::{announcements, ServiceCommand};
pub(crate) use driver::{
    AnnouncementHealth, CarrierLimits, DriverOptions, GroupDriver, GroupDriverError,
};
pub use driver::{GroupServiceError, GroupUnavailableReason};
pub(crate) use routes::Router;

use effects::EffectDiagnostics;
use prns_groups_reticulum as transport;
use prns_host::IdentityHash;
use prns_host_runtime::{
    owner::{HostClient, SessionError},
    service_scope::{HostDispatchGate, HostServiceScope, HostServiceScopeError},
};
use prns_identities::owned::{CatalogKeyLease, DispatchLease};
use routes::RouteRegistration;
use std::sync::Arc;
use tokio::{runtime::Handle, sync::mpsc};

/// The endpoint retirement API accepts at most this many outgoing links.
const MAX_OUTGOING_LINKS: usize = 256;

#[derive(Debug, thiserror::Error)]
pub(crate) enum NetworkAttachError {
    #[error("the carrier's outgoing link count is outside 1..=256")]
    InvalidCapacity,
    #[error("could not reserve memory for the router")]
    Allocation,
    #[error("the host does not route application events to the runtime")]
    ApplicationEventsUnavailable,
    #[error("every route slot is in use")]
    Capacity,
    #[error("the identity already has a route")]
    DuplicateIdentity,
    #[error("the route belongs to another router")]
    WrongOwner,
    #[error("the route still has open work")]
    NotDrained,
    #[error("the host refused the request: {0:?}")]
    Host(SessionError),
    #[error("the host service scope refused the request: {0:?}")]
    Scope(HostServiceScopeError),
    #[error("the group transport rejected its configuration")]
    Transport(#[source] transport::NetworkError),
}

/// A host client and the runtime's executor, attached to the driver. Clones
/// stop neither. The executor must outlive every task the driver spawns; the
/// runtime keeps it until the driver has drained.
#[derive(Clone)]
pub(crate) struct NetworkContext {
    host: HostClient,
    executor: Handle,
    router: Router,
    diagnostics: EffectDiagnostics,
}
impl NetworkContext {
    /// `router` must be the router installed in this host's embedding.
    pub(crate) fn attach(
        host: HostClient,
        executor: Handle,
        router: Router,
    ) -> Result<Self, NetworkAttachError> {
        if host.application_event_dispatch()
            != prns_host_runtime::ApplicationEventDispatch::EmbeddingCallback
        {
            return Err(NetworkAttachError::ApplicationEventsUnavailable);
        }
        host.service_client().map_err(NetworkAttachError::Host)?;
        Ok(Self {
            host,
            executor,
            router,
            diagnostics: EffectDiagnostics::default(),
        })
    }

    pub(crate) fn host(&self) -> &HostClient {
        &self.host
    }

    pub(crate) fn executor(&self) -> &Handle {
        &self.executor
    }

    /// The latest failed host effect, readable after the driver is gone.
    pub(crate) fn diagnostics(&self) -> EffectDiagnostics {
        self.diagnostics.clone()
    }

    /// Build the route and ingress queues for one identity before any host
    /// endpoint is registered. The driver owns the result until teardown.
    fn prepare(
        &self,
        dispatch: DispatchLease,
        key: CatalogKeyLease,
        limits: CarrierLimits,
    ) -> Result<PreparedRoute, NetworkAttachError> {
        if limits.outgoing_links == 0 || limits.outgoing_links > MAX_OUTGOING_LINKS {
            return Err(NetworkAttachError::InvalidCapacity);
        }
        let identity = IdentityHash::new(*key.material().identity_hash().as_bytes());
        let sync_destination =
            transport::destination_for(identity).map_err(NetworkAttachError::Transport)?;
        let enrollment_destination = transport::enrollment_destination_for(identity)
            .map_err(NetworkAttachError::Transport)?;
        let (sync, sync_jobs) = transport::Ingress::new(sync_destination, limits.sync)
            .map_err(NetworkAttachError::Transport)?;
        let (enrollment, enrollment_jobs) =
            transport::enrollment::Ingress::new(enrollment_destination, limits.enrollment)
                .map_err(NetworkAttachError::Transport)?;
        let scope = HostServiceScope::new_restricted(
            self.host.clone(),
            identity,
            vec![sync_destination, enrollment_destination],
            limits.operations,
            limits.outgoing_links,
            Arc::new(Dispatch(dispatch.clone())),
        )
        .map_err(NetworkAttachError::Scope)?;
        let registration = self.router.register(routes::Route {
            dispatch,
            scope,
            sync,
            enrollment,
            sync_destination,
            enrollment_destination,
            _key: key,
        })?;
        Ok(PreparedRoute {
            registration,
            sync_jobs,
            enrollment_jobs,
        })
    }
}

struct Dispatch(DispatchLease);
impl HostDispatchGate for Dispatch {
    fn is_open(&self) -> bool {
        self.0.is_open()
    }
}

/// The ingress queues belong to the runner task. Losing a result waiter must
/// not drop them or remove the route.
struct PreparedRoute {
    registration: RouteRegistration,
    sync_jobs: mpsc::Receiver<transport::RequestJob>,
    enrollment_jobs: mpsc::Receiver<transport::enrollment::RequestJob>,
}
