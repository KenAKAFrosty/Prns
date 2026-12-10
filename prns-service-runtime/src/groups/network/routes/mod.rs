//! Routes host application events to the identities whose group endpoints
//! are registered.
#[cfg(test)]
mod tests;

use super::{transport, NetworkAttachError};
use crate::MAX_IDENTITIES;
use prns_host::DestinationHash;
use prns_host_runtime::{service_scope::HostServiceScope, ApplicationEventDispatch, HostEmbedding};
use prns_identities::owned::{CatalogKeyLease, DispatchLease};
use prns_runtime::runtime::PrnsEvent;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

struct RouteTable {
    routes: Vec<Option<Arc<Route>>>,
}

/// A fixed table of the routes of active identities. It holds ingress and
/// cleanup resources, not identity authority.
#[derive(Clone)]
pub(crate) struct Router(Arc<Mutex<RouteTable>>);
impl Router {
    pub(crate) fn new() -> Result<Self, NetworkAttachError> {
        let mut routes = Vec::new();
        routes
            .try_reserve_exact(MAX_IDENTITIES)
            .map_err(|_| NetworkAttachError::Allocation)?;
        routes.resize_with(MAX_IDENTITIES, || None);
        Ok(Self(Arc::new(Mutex::new(RouteTable { routes }))))
    }

    fn lock(&self) -> MutexGuard<'_, RouteTable> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the host's application events. A callback the embedding already
    /// has still receives every event, after the routes have seen it. The host
    /// no longer queues application events for other readers.
    pub(crate) fn install(&self, embedding: &mut HostEmbedding) {
        let router = self.clone();
        let mut previous = embedding.on_event.take();
        embedding.on_event = Some(Box::new(move |event| {
            router.on_event_ref(&event);
            if let Some(previous) = &mut previous {
                previous(event);
            }
        }));
        embedding.application_events = ApplicationEventDispatch::EmbeddingCallback;
    }

    pub(crate) fn on_event_ref(&self, event: &PrnsEvent<'_>) {
        // Copy only the Arcs under the lock, without allocating. Scope locks,
        // filtering and dropping keys all happen after it is released.
        let mut routes: [Option<Arc<Route>>; MAX_IDENTITIES] = std::array::from_fn(|_| None);
        {
            let table = self.lock();
            for (copy, source) in routes.iter_mut().zip(&table.routes) {
                *copy = source.clone();
            }
        }
        for route in routes.into_iter().flatten() {
            // LinkClosed still reaches a fenced scope.
            route.scope.on_event_ref(event);
            if route.scope.check_open().is_ok() {
                route.sync.on_event_ref(event);
                route.enrollment.on_event_ref(event);
            }
        }
    }

    pub(super) fn register(&self, route: Route) -> Result<RouteRegistration, NetworkAttachError> {
        let route = Arc::new(route);
        {
            let mut table = self.lock();
            if table
                .routes
                .iter()
                .flatten()
                .any(|existing| existing.scope.identity_hash() == route.scope.identity_hash())
            {
                return Err(NetworkAttachError::DuplicateIdentity);
            }
            let slot = table
                .routes
                .iter_mut()
                .find(|slot| slot.is_none())
                .ok_or(NetworkAttachError::Capacity)?;
            *slot = Some(route.clone());
        }
        Ok(RouteRegistration {
            router: self.clone(),
            route,
            removal: Removal::Registered,
        })
    }
}

pub(super) struct Route {
    pub dispatch: DispatchLease,
    pub scope: HostServiceScope,
    pub sync: transport::Ingress,
    pub enrollment: transport::enrollment::Ingress,
    pub sync_destination: DestinationHash,
    pub enrollment_destination: DestinationHash,
    pub _key: CatalogKeyLease,
}

enum Removal {
    Registered,
    Removed,
}

/// Keep this until the runner has stopped, the host operations have drained
/// and both endpoints have retired. Dropping it does not remove the route: an
/// uncertain cleanup keeps the route, its key and the catalog lock.
#[must_use = "a route must be finished after its endpoints retire"]
pub(crate) struct RouteRegistration {
    router: Router,
    route: Arc<Route>,
    removal: Removal,
}
impl RouteRegistration {
    pub(crate) fn scope(&self) -> &HostServiceScope {
        &self.route.scope
    }

    pub(crate) fn sync_destination(&self) -> DestinationHash {
        self.route.sync_destination
    }

    pub(crate) fn enrollment_destination(&self) -> DestinationHash {
        self.route.enrollment_destination
    }

    /// Call only after both endpoints have retired. This also requires the
    /// scope's fence, settled operations and no unreported link results. A
    /// link snapshot is not evidence that the endpoints retired.
    pub(crate) fn finish(&mut self) -> Result<(), NetworkAttachError> {
        if matches!(self.removal, Removal::Removed) {
            return Ok(());
        }
        if self.route.dispatch.is_open() {
            return Err(NetworkAttachError::NotDrained);
        }
        self.route
            .scope
            .outgoing_links()
            .map_err(NetworkAttachError::Scope)?;
        let removed = {
            let mut table = self.router.lock();
            let slot = table
                .routes
                .iter_mut()
                .find(|slot| {
                    slot.as_ref()
                        .is_some_and(|route| Arc::ptr_eq(route, &self.route))
                })
                .ok_or(NetworkAttachError::WrongOwner)?;
            slot.take()
        };
        // Drop the key and host client outside the router lock.
        drop(removed);
        self.removal = Removal::Removed;
        Ok(())
    }
}
