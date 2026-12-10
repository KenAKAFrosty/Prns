//! The runtime's state: one value per axis, in one `watch` channel. Every
//! wait in the runtime, the caller's and the lifecycle thread's, is a wait for
//! this value to change.
use super::error::{
    CleanupFailure, CloseError, LocalUnavailable, NetworkError, NetworkUnavailable, OpenError,
    StartNetworkingError, StopNetworkingError,
};
use super::options::NetworkStart;
use super::status::{
    CleanupRetry, IdentityDiagnostic, LocalStatus, NetworkGeneration, NetworkStatus, RuntimeStatus,
};
use crate::worker::{Observers, ServiceWorker};
#[cfg(feature = "connections")]
use prns_host_runtime::connections::BindingClient;
use prns_host_runtime::owner::HostClientScope;
use prns_host_runtime::ApplicationEventDispatch;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

/// The result of one network change, once it has one.
pub(super) type Outcome = Option<Result<(), Arc<NetworkError>>>;

pub(super) enum LocalState {
    Opening,
    Ready(Arc<ServiceWorker>),
    Closing,
    Closed,
    Failed(Arc<OpenError>),
    Unresolved {
        cause: Arc<CleanupFailure>,
        retry: CleanupRetry,
    },
}
impl LocalState {
    fn unavailable(&self) -> Result<&Arc<ServiceWorker>, LocalUnavailable> {
        match self {
            Self::Ready(worker) => Ok(worker),
            Self::Opening => Err(LocalUnavailable::Opening),
            Self::Closing => Err(LocalUnavailable::Closing),
            Self::Closed => Err(LocalUnavailable::Closed),
            Self::Failed(cause) => Err(LocalUnavailable::Failed(cause.clone())),
            Self::Unresolved { cause, .. } => Err(LocalUnavailable::Unresolved(cause.clone())),
        }
    }

    /// Whether the runtime still accepts network changes.
    fn admits_network(&self) -> Result<(), LocalUnavailable> {
        match self {
            Self::Opening | Self::Ready(_) => Ok(()),
            Self::Closing | Self::Closed | Self::Failed(_) | Self::Unresolved { .. } => {
                self.unavailable().map(drop)
            }
        }
    }

    /// The result of the close in progress, once it has one.
    pub(super) fn close_result(&self) -> Option<Result<(), CloseError>> {
        match self {
            Self::Opening | Self::Ready(_) | Self::Closing => None,
            Self::Closed | Self::Failed(_) => Some(Ok(())),
            Self::Unresolved {
                cause,
                retry: CleanupRetry::Available,
            } => Some(Err(CloseError::CleanupFailed {
                cause: cause.clone(),
            })),
            Self::Unresolved {
                cause,
                retry: CleanupRetry::Abandoned,
            } => Some(Err(CloseError::CleanupAbandoned {
                cause: cause.clone(),
            })),
        }
    }

    fn status(&self) -> LocalStatus {
        match self {
            Self::Opening => LocalStatus::Opening,
            Self::Ready(_) => LocalStatus::Ready,
            Self::Closing => LocalStatus::Closing,
            Self::Closed => LocalStatus::Closed,
            Self::Failed(cause) => LocalStatus::Failed {
                cause: cause.clone(),
            },
            Self::Unresolved { cause, retry } => LocalStatus::Unresolved {
                cause: cause.clone(),
                retry: *retry,
            },
        }
    }
}

/// The saved-connection binding of a running host.
#[cfg(feature = "connections")]
pub(super) enum Binding {
    Off,
    Bound(BindingClient),
}

/// What a finished start publishes.
pub(super) struct Published {
    pub host: HostClientScope,
    #[cfg(feature = "connections")]
    pub binding: Binding,
}

pub(super) enum NetworkState {
    Offline,
    Starting {
        generation: NetworkGeneration,
    },
    Ready {
        generation: NetworkGeneration,
        published: Published,
    },
    Stopping {
        generation: NetworkGeneration,
    },
    Failed {
        generation: NetworkGeneration,
        cause: Arc<NetworkError>,
    },
    Unresolved {
        generation: NetworkGeneration,
        cause: Arc<NetworkError>,
        retry: CleanupRetry,
    },
}
impl NetworkState {
    fn status(&self) -> NetworkStatus {
        match self {
            Self::Offline => NetworkStatus::Offline,
            Self::Starting { generation } => NetworkStatus::Starting {
                generation: *generation,
            },
            Self::Ready { generation, .. } => NetworkStatus::Ready {
                generation: *generation,
            },
            Self::Stopping { generation } => NetworkStatus::Stopping {
                generation: *generation,
            },
            Self::Failed { generation, cause } => NetworkStatus::Failed {
                generation: *generation,
                cause: cause.clone(),
            },
            Self::Unresolved {
                generation,
                cause,
                retry,
            } => NetworkStatus::Unresolved {
                generation: *generation,
                cause: cause.clone(),
                retry: *retry,
            },
        }
    }

    fn ready(&self) -> Result<(NetworkGeneration, &Published), NetworkUnavailable> {
        match self {
            Self::Ready {
                generation,
                published,
            } => Ok((*generation, published)),
            Self::Offline => Err(NetworkUnavailable::Offline),
            Self::Starting { generation } => Err(NetworkUnavailable::Starting {
                generation: *generation,
            }),
            Self::Stopping { generation } => Err(NetworkUnavailable::Stopping {
                generation: *generation,
            }),
            Self::Failed { generation, cause } => Err(NetworkUnavailable::Failed {
                generation: *generation,
                cause: cause.clone(),
            }),
            Self::Unresolved {
                generation, cause, ..
            } => Err(NetworkUnavailable::Unresolved {
                generation: *generation,
                cause: cause.clone(),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RequestKind {
    Start,
    Stop,
}

/// A network change and the channel its result goes to. Requests live in the
/// state until they resolve, so a panic in the lifecycle can still answer
/// them.
pub(super) struct Request {
    pub kind: RequestKind,
    pub generation: NetworkGeneration,
    completion: watch::Sender<Outcome>,
}
impl Request {
    fn new(kind: RequestKind, generation: NetworkGeneration) -> (Self, NetworkChange) {
        let (completion, outcome) = watch::channel(None);
        (
            Self {
                kind,
                generation,
                completion,
            },
            NetworkChange {
                generation,
                outcome,
            },
        )
    }

    fn resolve(self, result: Result<(), Arc<NetworkError>>) {
        self.completion.send_replace(Some(result));
    }

    fn change(&self) -> NetworkChange {
        NetworkChange {
            generation: self.generation,
            outcome: self.completion.subscribe(),
        }
    }
}

/// Whether the caller still holds the runtime. Without it nobody can ask for
/// a retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Held,
    Dropped,
}

pub(super) struct State {
    pub local: LocalState,
    pub network: NetworkState,
    /// The last generation handed out.
    pub generation: NetworkGeneration,
    /// The change the lifecycle has not taken yet.
    pub queued: Option<Request>,
    /// The change the lifecycle is running.
    pub active: Option<Request>,
    pub owner: Owner,
}

impl State {
    /// Whether networking is ready, or `None` while a host is starting.
    pub(super) fn network_ready(&self) -> Option<Result<NetworkGeneration, NetworkUnavailable>> {
        if let Err(reason) = self.local.admits_network() {
            return Some(Err(NetworkUnavailable::Local(reason)));
        }
        match &self.network {
            NetworkState::Starting { .. } => None,
            NetworkState::Offline
            | NetworkState::Ready { .. }
            | NetworkState::Stopping { .. }
            | NetworkState::Failed { .. }
            | NetworkState::Unresolved { .. } => {
                Some(self.network.ready().map(|(generation, _)| generation))
            }
        }
    }
}

/// The next thing the lifecycle does.
pub(super) enum Next {
    Close,
    Start {
        generation: NetworkGeneration,
        start: Box<NetworkStart>,
    },
    Stop {
        generation: NetworkGeneration,
    },
}

/// How a network cleanup ended.
pub(super) enum Release {
    Complete,
    /// The host stopped but reported an error.
    Failed(Arc<NetworkError>),
    Unresolved {
        cause: Arc<NetworkError>,
        retry: CleanupRetry,
    },
}

/// Whether the caller asked to retry a failed cleanup.
pub(super) enum Retry {
    Requested,
    OwnerGone,
}

pub(super) struct Shared {
    state: watch::Sender<State>,
    // A host embedding holds callbacks that need not be `Sync`, so a queued
    // start's input waits here instead of in the state.
    start: Mutex<Option<NetworkStart>>,
    observers: Observers,
}
impl Shared {
    pub(super) fn new(observers: Observers) -> Self {
        let (state, _) = watch::channel(State {
            local: LocalState::Opening,
            network: NetworkState::Offline,
            generation: NetworkGeneration::new(0),
            queued: None,
            active: None,
            owner: Owner::Held,
        });
        Self {
            state,
            start: Mutex::new(None),
            observers,
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<State> {
        self.state.subscribe()
    }

    fn start_slot(&self) -> std::sync::MutexGuard<'_, Option<NetworkStart>> {
        self.start.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn status(&self) -> RuntimeStatus {
        let (local, network) = {
            let state = self.state.borrow();
            (state.local.status(), state.network.status())
        };
        RuntimeStatus {
            local,
            network,
            announcement_failure: self.observers.announcements.latest(),
            latest_identity_diagnostic: self.observers.diagnostics.latest().map(|diagnostic| {
                IdentityDiagnostic {
                    identity: diagnostic.identity,
                    error: diagnostic.error,
                }
            }),
        }
    }

    pub(super) fn worker(&self) -> Result<Arc<ServiceWorker>, LocalUnavailable> {
        self.state.borrow().local.unavailable().cloned()
    }

    pub(super) fn host(&self) -> Result<prns_host_runtime::owner::HostClient, NetworkUnavailable> {
        let state = self.state.borrow();
        state
            .local
            .unavailable()
            .map_err(NetworkUnavailable::Local)?;
        Ok(state.network.ready()?.1.host.client())
    }

    #[cfg(feature = "connections")]
    pub(super) fn binding(&self) -> Result<BindingClient, NetworkUnavailable> {
        let state = self.state.borrow();
        state
            .local
            .unavailable()
            .map_err(NetworkUnavailable::Local)?;
        match &state.network.ready()?.1.binding {
            Binding::Bound(client) => Ok(client.clone()),
            Binding::Off => Err(NetworkUnavailable::NoSavedConnections),
        }
    }

    pub(super) fn request_start(
        &self,
        start: NetworkStart,
    ) -> Result<NetworkChange, StartNetworkingError> {
        if start.embedding.application_events == ApplicationEventDispatch::EmbeddingCallback
            && start.embedding.on_event.is_none()
        {
            return Err(StartNetworkingError::EmbeddingCallbackMissing);
        }
        let mut start = Some(start);
        let mut admitted = Err(StartNetworkingError::GenerationsExhausted);
        self.state.send_if_modified(|state| {
            admitted = admit_start(state);
            let accepted = admitted.is_ok();
            if accepted {
                *self.start_slot() = start.take();
            }
            accepted
        });
        // A refused start is dropped here, outside every lock.
        drop(start);
        admitted
    }

    pub(super) fn request_stop(&self) -> Result<NetworkChange, StopNetworkingError> {
        let mut cancelled = None;
        let mut superseded = None;
        let mut admitted = Err(StopNetworkingError::Local(LocalUnavailable::Opening));
        self.state.send_if_modified(|state| {
            let (result, changed) = admit_stop(state);
            if changed.superseded.is_some() {
                cancelled = self.start_slot().take();
            }
            superseded = changed.superseded;
            admitted = result;
            changed.modified
        });
        if let Some(request) = superseded {
            request.resolve(Err(Arc::new(NetworkError::Superseded)));
        }
        drop(cancelled);
        admitted
    }

    /// Fence clients and ask the lifecycle to close. Returns the worker the
    /// state held, so its queue can be fenced outside the state lock.
    pub(super) fn request_close(&self, owner: Owner) {
        let mut retired = None;
        let mut cancelled = None;
        let mut answered = None;
        self.state.send_if_modified(|state| {
            let owner_changed = state.owner != owner && owner == Owner::Dropped;
            if owner_changed {
                state.owner = Owner::Dropped;
            }
            let closing = match &state.local {
                LocalState::Opening
                | LocalState::Unresolved {
                    retry: CleanupRetry::Available,
                    ..
                } => true,
                LocalState::Ready(_) => true,
                LocalState::Closing
                | LocalState::Closed
                | LocalState::Failed(_)
                | LocalState::Unresolved {
                    retry: CleanupRetry::Abandoned,
                    ..
                } => false,
            };
            if !closing {
                return owner_changed;
            }
            retired = match std::mem::replace(&mut state.local, LocalState::Closing) {
                LocalState::Ready(worker) => Some(worker),
                LocalState::Opening
                | LocalState::Closing
                | LocalState::Closed
                | LocalState::Failed(_)
                | LocalState::Unresolved { .. } => None,
            };
            if let NetworkState::Ready { published, .. } = &state.network {
                published.host.fence();
            }
            if let Some(request) = state.queued.take() {
                if request.kind == RequestKind::Start {
                    cancelled = self.start_slot().take();
                }
                answered = Some(request);
            }
            true
        });
        // The worker stops admitting work now, even if the lifecycle is busy.
        if let Some(worker) = retired {
            worker.request_close();
        }
        if let Some(request) = answered {
            request.resolve(Err(Arc::new(NetworkError::Closing)));
        }
        drop(cancelled);
    }

    /// Local data opened. Returns false if a close was requested meanwhile.
    pub(super) fn opened(&self, worker: &Arc<ServiceWorker>) -> bool {
        let mut ready = false;
        self.state.send_if_modified(|state| match state.local {
            LocalState::Opening => {
                state.local = LocalState::Ready(worker.clone());
                ready = true;
                true
            }
            LocalState::Ready(_)
            | LocalState::Closing
            | LocalState::Closed
            | LocalState::Failed(_)
            | LocalState::Unresolved { .. } => false,
        });
        ready
    }

    /// Local data did not open. The runtime holds nothing.
    pub(super) fn open_failed(&self, error: OpenError) {
        let cancelled = self.settle(
            LocalState::Failed(Arc::new(error)),
            NetworkError::LocalUnavailable,
        );
        drop(cancelled);
    }

    /// Cleanup cannot make progress. Every waiter is answered.
    pub(super) fn abandon(&self, cause: CleanupFailure, network: NetworkError) {
        let cancelled = self.settle(
            LocalState::Unresolved {
                cause: Arc::new(cause),
                retry: CleanupRetry::Abandoned,
            },
            network,
        );
        drop(cancelled);
    }

    /// A host the lifecycle may have started cannot be shown to have stopped,
    /// so it stays unresolved with no retry.
    fn settle(&self, local: LocalState, network: NetworkError) -> Option<NetworkStart> {
        let network = Arc::new(network);
        let mut cancelled = None;
        let mut answered = [None, None];
        let mut retired = None;
        self.state.send_modify(|state| {
            state.local = local;
            let taken = state.active.is_some();
            answered = [state.queued.take(), state.active.take()];
            cancelled = self.start_slot().take();
            let settled = match &state.network {
                NetworkState::Offline | NetworkState::Failed { .. } => None,
                // The lifecycle never took this start, so nothing was started.
                NetworkState::Starting { .. } if !taken => Some(NetworkState::Offline),
                NetworkState::Starting { generation }
                | NetworkState::Ready { generation, .. }
                | NetworkState::Stopping { generation } => Some(NetworkState::Unresolved {
                    generation: *generation,
                    cause: network.clone(),
                    retry: CleanupRetry::Abandoned,
                }),
                NetworkState::Unresolved {
                    generation, cause, ..
                } => Some(NetworkState::Unresolved {
                    generation: *generation,
                    cause: cause.clone(),
                    retry: CleanupRetry::Abandoned,
                }),
            };
            retired = settled.map(|settled| std::mem::replace(&mut state.network, settled));
        });
        // Dropping a ready host's scope fences the clients it lent.
        drop(retired);
        for request in answered.into_iter().flatten() {
            request.resolve(Err(network.clone()));
        }
        cancelled
    }

    /// Wait for a queued change or a close.
    pub(super) async fn next(&self, state: &mut watch::Receiver<State>) -> Next {
        loop {
            let waited = state
                .wait_for(|state| match state.local {
                    LocalState::Ready(_) => state.queued.is_some(),
                    LocalState::Opening
                    | LocalState::Closing
                    | LocalState::Closed
                    | LocalState::Failed(_)
                    | LocalState::Unresolved { .. } => true,
                })
                .await;
            let stopped = waited.is_err();
            drop(waited);
            if stopped {
                return Next::Close;
            }
            let mut next = None;
            let mut orphaned = None;
            self.state.send_if_modified(|state| {
                if !matches!(state.local, LocalState::Ready(_)) {
                    next = Some(Next::Close);
                    return false;
                }
                let Some(request) = state.queued.take() else {
                    return false;
                };
                let start = match request.kind {
                    RequestKind::Start => self.start_slot().take(),
                    RequestKind::Stop => None,
                };
                match request.kind {
                    RequestKind::Start => match start {
                        Some(start) => {
                            next = Some(Next::Start {
                                generation: request.generation,
                                start: Box::new(start),
                            });
                            state.active = Some(request);
                            false
                        }
                        None => {
                            state.network = NetworkState::Offline;
                            orphaned = Some(request);
                            true
                        }
                    },
                    RequestKind::Stop => {
                        next = Some(Next::Stop {
                            generation: request.generation,
                        });
                        state.active = Some(request);
                        false
                    }
                }
            });
            if let Some(request) = orphaned {
                request.resolve(Err(Arc::new(NetworkError::Superseded)));
            }
            if let Some(next) = next {
                return next;
            }
        }
    }

    /// Whether the start of `generation` should continue.
    pub(super) fn still_starting(&self, generation: NetworkGeneration) -> Result<(), NetworkError> {
        let state = self.state.borrow();
        match (&state.local, &state.network) {
            (
                LocalState::Ready(_),
                NetworkState::Starting {
                    generation: current,
                },
            ) if *current == generation => Ok(()),
            (LocalState::Ready(_), _) => Err(NetworkError::Superseded),
            (
                LocalState::Opening
                | LocalState::Closing
                | LocalState::Closed
                | LocalState::Failed(_)
                | LocalState::Unresolved { .. },
                _,
            ) => Err(NetworkError::Closing),
        }
    }

    pub(super) fn start_succeeded(&self, generation: NetworkGeneration, published: Published) {
        let mut retired = None;
        let mut answer = None;
        self.state.send_modify(|state| {
            let request = state.active.take();
            let result = match (&state.local, &state.network) {
                (
                    LocalState::Ready(_),
                    NetworkState::Starting {
                        generation: current,
                    },
                ) if *current == generation => {
                    state.network = NetworkState::Ready {
                        generation,
                        published,
                    };
                    Ok(())
                }
                (LocalState::Ready(_), _) => {
                    retired = Some(published);
                    Err(Arc::new(NetworkError::Superseded))
                }
                (
                    LocalState::Opening
                    | LocalState::Closing
                    | LocalState::Closed
                    | LocalState::Failed(_)
                    | LocalState::Unresolved { .. },
                    _,
                ) => {
                    retired = Some(published);
                    Err(Arc::new(NetworkError::Closing))
                }
            };
            answer = request.map(|request| (request, result));
        });
        // Dropping the scope fences the host clients it lent.
        drop(retired);
        if let Some((request, result)) = answer {
            request.resolve(result);
        }
    }

    pub(super) fn start_failed(
        &self,
        generation: NetworkGeneration,
        error: NetworkError,
        release: Release,
    ) {
        let error = Arc::new(error);
        let mut answered = None;
        self.state.send_modify(|state| {
            answered = state.active.take();
            let current = matches!(
                (&state.local, &state.network),
                (LocalState::Ready(_), NetworkState::Starting { generation: current })
                    if *current == generation
            );
            if !current {
                return;
            }
            state.network = match release {
                // The host stopped either way. The start's own error is the
                // one the caller can act on.
                Release::Complete | Release::Failed(_) => NetworkState::Failed {
                    generation,
                    cause: error.clone(),
                },
                Release::Unresolved { cause, retry } => NetworkState::Unresolved {
                    generation,
                    cause,
                    retry,
                },
            };
        });
        if let Some(request) = answered {
            request.resolve(Err(error));
        }
    }

    pub(super) fn stop_finished(&self, generation: NetworkGeneration, release: Release) {
        let mut answer = None;
        self.state.send_modify(|state| {
            let (network, result) = match release {
                Release::Complete => (NetworkState::Offline, Ok(())),
                Release::Failed(cause) => (
                    NetworkState::Failed {
                        generation,
                        cause: cause.clone(),
                    },
                    Err(cause),
                ),
                Release::Unresolved { cause, retry } => (
                    NetworkState::Unresolved {
                        generation,
                        cause: cause.clone(),
                        retry,
                    },
                    Err(cause),
                ),
            };
            answer = state.active.take().map(|request| (request, result));
            if matches!(state.local, LocalState::Ready(_)) {
                state.network = network;
            }
        });
        if let Some((request, result)) = answer {
            request.resolve(result);
        }
    }

    /// A retryable cleanup failed during close. Waits until the caller asks
    /// for a retry, or returns at once if nobody can.
    pub(super) async fn cleanup_failed(&self, cause: Arc<NetworkError>) -> Retry {
        let mut owner = Owner::Held;
        self.state.send_modify(|state| {
            owner = state.owner;
            state.network = NetworkState::Unresolved {
                generation: state.generation,
                cause: cause.clone(),
                retry: CleanupRetry::Available,
            };
            if owner == Owner::Held {
                state.local = LocalState::Unresolved {
                    cause: Arc::new(CleanupFailure::Network(cause.clone())),
                    retry: CleanupRetry::Available,
                };
            }
        });
        if owner == Owner::Dropped {
            return Retry::OwnerGone;
        }
        let mut state = self.subscribe();
        let waited = state
            .wait_for(|state| {
                matches!(state.local, LocalState::Closing) || state.owner == Owner::Dropped
            })
            .await;
        match waited {
            Ok(state) if matches!(state.local, LocalState::Closing) => Retry::Requested,
            Ok(_) | Err(_) => Retry::OwnerGone,
        }
    }

    /// Close finished. `local` is the result of closing the storage worker
    /// and `network` the result of releasing the host.
    pub(super) fn closed(&self, local: Result<(), CleanupFailure>, network: Release) {
        let mut answered = [None, None];
        self.state.send_modify(|state| {
            let generation = state.generation;
            answered = [state.queued.take(), state.active.take()];
            let network_cause = match &network {
                Release::Unresolved { cause, .. } => Some(cause.clone()),
                Release::Complete | Release::Failed(_) => None,
            };
            state.network = match network {
                Release::Complete => NetworkState::Offline,
                Release::Failed(cause) => NetworkState::Failed { generation, cause },
                Release::Unresolved { cause, .. } => NetworkState::Unresolved {
                    generation,
                    cause,
                    retry: CleanupRetry::Abandoned,
                },
            };
            state.local = match (local, network_cause) {
                (Ok(()), None) => LocalState::Closed,
                (Err(cause), _) => LocalState::Unresolved {
                    cause: Arc::new(cause),
                    retry: CleanupRetry::Abandoned,
                },
                (Ok(()), Some(cause)) => LocalState::Unresolved {
                    cause: Arc::new(CleanupFailure::Network(cause)),
                    retry: CleanupRetry::Abandoned,
                },
            };
        });
        let closing = Arc::new(NetworkError::Closing);
        for request in answered.into_iter().flatten() {
            request.resolve(Err(closing.clone()));
        }
    }
}

fn admit_start(state: &mut State) -> Result<NetworkChange, StartNetworkingError> {
    state
        .local
        .admits_network()
        .map_err(StartNetworkingError::Local)?;
    match &state.network {
        NetworkState::Offline | NetworkState::Failed { .. } => {}
        NetworkState::Starting { generation } | NetworkState::Ready { generation, .. } => {
            return Err(StartNetworkingError::NetworkAlreadyStarted {
                generation: *generation,
            })
        }
        NetworkState::Stopping { generation } => {
            return Err(StartNetworkingError::Stopping {
                generation: *generation,
            })
        }
        NetworkState::Unresolved {
            generation, cause, ..
        } => {
            return Err(StartNetworkingError::Unresolved {
                generation: *generation,
                cause: cause.clone(),
            })
        }
    }
    let generation = state
        .generation
        .get()
        .checked_add(1)
        .map(NetworkGeneration::new)
        .ok_or(StartNetworkingError::GenerationsExhausted)?;
    let (request, change) = Request::new(RequestKind::Start, generation);
    state.generation = generation;
    state.network = NetworkState::Starting { generation };
    state.queued = Some(request);
    Ok(change)
}

struct StopAdmission {
    modified: bool,
    superseded: Option<Request>,
}

fn admit_stop(state: &mut State) -> (Result<NetworkChange, StopNetworkingError>, StopAdmission) {
    let unchanged = StopAdmission {
        modified: false,
        superseded: None,
    };
    if let Err(error) = state.local.admits_network() {
        return (Err(StopNetworkingError::Local(error)), unchanged);
    }
    let settled = |generation| {
        let (request, change) = Request::new(RequestKind::Stop, generation);
        request.resolve(Ok(()));
        change
    };
    match &state.network {
        NetworkState::Offline => (Ok(settled(state.generation)), unchanged),
        NetworkState::Failed { generation, .. } => {
            let change = settled(*generation);
            state.network = NetworkState::Offline;
            (
                Ok(change),
                StopAdmission {
                    modified: true,
                    superseded: None,
                },
            )
        }
        NetworkState::Stopping { .. } => {
            let joined = [&state.queued, &state.active]
                .into_iter()
                .flatten()
                .find(|request| request.kind == RequestKind::Stop)
                .map(Request::change);
            match joined {
                Some(change) => (Ok(change), unchanged),
                None => queue_stop(state),
            }
        }
        NetworkState::Starting { generation } => {
            let generation = *generation;
            let queued_start = state
                .queued
                .as_ref()
                .is_some_and(|request| request.kind == RequestKind::Start);
            if queued_start {
                // The lifecycle has not taken the start: nothing was started.
                let superseded = state.queued.take();
                state.network = NetworkState::Offline;
                (
                    Ok(settled(generation)),
                    StopAdmission {
                        modified: true,
                        superseded,
                    },
                )
            } else {
                queue_stop(state)
            }
        }
        NetworkState::Ready { .. } => queue_stop(state),
        NetworkState::Unresolved {
            retry: CleanupRetry::Available,
            ..
        } => queue_stop(state),
        NetworkState::Unresolved {
            generation,
            cause,
            retry: CleanupRetry::Abandoned,
        } => (
            Err(StopNetworkingError::Unresolved {
                generation: *generation,
                cause: cause.clone(),
            }),
            unchanged,
        ),
    }
}

fn queue_stop(state: &mut State) -> (Result<NetworkChange, StopNetworkingError>, StopAdmission) {
    let generation = state.generation;
    let (request, change) = Request::new(RequestKind::Stop, generation);
    // Replacing a ready host's scope fences the clients it lent.
    state.network = NetworkState::Stopping { generation };
    state.queued = Some(request);
    (
        Ok(change),
        StopAdmission {
            modified: true,
            superseded: None,
        },
    )
}

/// One network change. Dropping it cancels nothing.
#[derive(Clone)]
pub struct NetworkChange {
    generation: NetworkGeneration,
    outcome: watch::Receiver<Outcome>,
}
impl NetworkChange {
    /// The host generation this change belongs to.
    pub fn generation(&self) -> NetworkGeneration {
        self.generation
    }

    /// Wait until the change has finished. A start resolves `Ok` once the
    /// host runs and the group service is attached; a stop resolves `Ok` once
    /// the host has stopped.
    pub async fn wait(&self) -> Result<(), Arc<NetworkError>> {
        let mut outcome = self.outcome.clone();
        loop {
            if let Some(result) = outcome.borrow_and_update().as_ref() {
                return result.clone();
            }
            if outcome.changed().await.is_err() {
                return Err(Arc::new(NetworkError::LifecyclePanicked));
            }
        }
    }
}
