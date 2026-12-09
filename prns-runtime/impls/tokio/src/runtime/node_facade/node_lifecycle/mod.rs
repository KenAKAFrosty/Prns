use portable_atomic::AtomicU64;
use std::collections::HashMap;
use std::fmt;
use std::future::{poll_fn, Future};
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use futures_util::task::AtomicWaker;
use futures_util::FutureExt;
use prns_core::entropy::EntropySource;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use crate::engine::{
    CommandId, EstablishLinkFailure, Journaled, LinkEstablished, PacketReceiptDelivered,
    PersistenceFlushTarget, PrnsCommand, ProofRequest, SendGroupFailure, SendPlainPacketFailure,
    SendSinglePacketFailure, SetTransportIdentityError,
};
use crate::identity::held::HoldIdentityError;
use crate::identity::{IdentityHash, Zeroizing, IDENTITY_SECRET_KEY_LEN};
use crate::manifold::driver::{
    self as manifold_driver, CryptoPoolConfig, Egress, HostCommand, SchedulerPolicy, TokioClock,
    TokioHost,
};
use crate::remote_control::{RemoteControlEndpoint, RemoteControlNodeIdentities};
use crate::routing::announce::AnnounceObservation;
use crate::routing::links::resources::ResourceMemoryLimits;
use crate::routing::links::LinkId;
use crate::routing::request_handlers::{RequestHandlerError, RequestPolicy};
use crate::storage::{GrowableHeap, StorageLayout, TablePushError};
use crate::units::RttMillis;
use crate::wire::DestinationHash;

use prns_runtime::runtime::{
    configure_preconfigured_destination, AssembledNode, ConfigurePreconfiguredDestinationError,
    Diagnostic,
};

use super::super::remote_control_controller_grants::{
    remote_control_controller_grant_lane, RemoteControlControllerGrantReceiver,
};
use super::super::remote_control_pairing_persistence::remote_control_pairing_persistence_lane;
use super::super::remote_control_pairing_persistence::RemoteControlAuthorizationPersistenceFailure;
use super::super::remote_control_target_accesses::{
    remote_control_target_access_lane, RemoteControlTargetAccessReceiver,
};
use super::super::request_endpoints::{RequestEndpoint, RequestEndpointSet, RespondToken};
use super::super::request_runner::{
    run_router, RemoteControlAuthorizationRuntime, RunnerRequest, REQUEST_QUEUE_DEPTH,
};
use super::super::{
    InterfaceStore, Message, PreConfiguredDestination, PrnsEvent, PrnsNodeRecipe, SendError,
};
use super::interface_lifecycle::{
    drive_interfaces_with_arbitration, DriverMsg, InterfaceArbitration,
};
use super::{persistence, AttachIntent, PrnsNodeHandle, PrnsNodeLocalHandle};

const LOCAL_COMMAND_DEPTH: usize = 128;

type AcceptedAnnounceObserver = Box<dyn for<'a> FnMut(AnnounceObservation<'a>) + Send>;

fn notify_accepted_announce(
    observer: &mut Option<AcceptedAnnounceObserver>,
    journaled: &Journaled<'_>,
) {
    if let Journaled::AnnounceHeard { observation, .. } = journaled {
        if let Some(observer) = observer.as_mut() {
            observer(*observation);
        }
    }
}

/// A node on the tokio host. Built from a [`PrnsNodeRecipe`] with [`new`](Self::new)
/// (synchronous: it wires the engine and spawns each interface), then driven by
/// [`run`](Self::run) or [`run_until`](Self::run_until). Hold [`handle`](Self::handle)
/// clones to drive it from other tasks or threads while either method owns the loop.
pub struct PrnsNode<
    St,
    R,
    F,
    S: StorageLayout,
    E = crate::runtime::OsEntropySource,
    C = prns_runtime::runtime::NoRemoteControlHostControls,
> {
    handle: PrnsNodeHandle,
    local_commands: Option<manifold_driver::LocalCommandProducer>,
    pub(super) host: TokioHost<E>,
    pub(super) node: AssembledNode<St, R, F, S, C>,
    manifold_wake: manifold_driver::ManifoldWakeReceiver,
    command_rx: UnboundedReceiver<HostCommand>,
    local_command_rx: manifold_driver::LocalCommandConsumer,
    remote_control_controller_grants_rx: RemoteControlControllerGrantReceiver,
    remote_control_target_accesses_rx: RemoteControlTargetAccessReceiver,
    iface_build_rx: UnboundedReceiver<DriverMsg>,
    accepted_announce_observer: Option<AcceptedAnnounceObserver>,
    #[cfg(feature = "link-diagnostics")]
    handshake_egress_observer: Option<crate::runtime::EgressHandshakeObserver>,
    pub(super) crypto_pool: CryptoPoolConfig,
    scheduler_policy: SchedulerPolicy,
    interface_arbitration: InterfaceArbitration,
    persistence: Option<persistence::NodePersistence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonRoutingIdentityError {
    Hold(HoldIdentityError),
    Configure(SetTransportIdentityError),
}

pub type SharedInstanceIdentityError = NonRoutingIdentityError;

impl<St, R, F, E: EntropySource, C> PrnsNode<St, R, F, GrowableHeap, E, C>
where
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
{
    /// Applies independent incoming and outgoing active Resource buffer budgets
    /// before the node is run.
    #[must_use]
    pub fn with_resource_memory_limits(mut self, limits: ResourceMemoryLimits) -> Self {
        self.node.engine.set_resource_memory_limits(limits);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterRequestEndpointError {
    Registration(TablePushError),
    Seed(RequestHandlerError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRunError {
    ManifoldPanicked,
    RequestEndpointrPanicked,
    InterfaceDriverPanicked,
    PersistenceFailed,
    PersistenceWorkerStopped,
    RemoteControlAuthorizationPersistenceFailed(RemoteControlAuthorizationPersistenceFailure),
}

impl fmt::Display for NodeRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManifoldPanicked => formatter.write_str("the node manifold panicked"),
            Self::RequestEndpointrPanicked => formatter.write_str("the request router panicked"),
            Self::InterfaceDriverPanicked => formatter.write_str("the interface driver panicked"),
            Self::PersistenceFailed => {
                formatter.write_str("the recipe-managed persistence worker could not save")
            }
            Self::PersistenceWorkerStopped => formatter.write_str(
                "the recipe-managed persistence worker stopped before completing its contract",
            ),
            Self::RemoteControlAuthorizationPersistenceFailed(failure) => write!(
                formatter,
                "remote-control authorization persistence could not be reconciled: {failure}"
            ),
        }
    }
}

impl std::error::Error for NodeRunError {}

/// A zero-sized ownership marker that keeps the whole node execution unit on the executor thread
/// which polls it. The engine lives inside `manifold`, while the interface and request futures are
/// sibling children of the same outer future. Making that outer future deliberately `!Send` locks
/// in their co-location without introducing a dedicated runtime, thread, queue, or wake boundary.
struct ExecutorThreadAnchor(PhantomData<Rc<()>>);

impl ExecutorThreadAnchor {
    const fn new() -> Self {
        Self(PhantomData)
    }

    fn finish<T>(self, result: T) -> T {
        result
    }
}

const REQUEST_TASK_READY: u8 = 1;
const REQUEST_TASK_POLLING: u8 = 1 << 1;

struct RequestTaskWake {
    state: AtomicU8,
    parent: AtomicWaker,
}

impl RequestTaskWake {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(REQUEST_TASK_READY),
            parent: AtomicWaker::new(),
        }
    }

    fn begin_poll(&self) -> bool {
        self.state.swap(REQUEST_TASK_POLLING, Ordering::AcqRel) & REQUEST_TASK_READY != 0
    }

    fn take_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) & REQUEST_TASK_READY != 0
            && self.state.fetch_and(!REQUEST_TASK_READY, Ordering::AcqRel) & REQUEST_TASK_READY != 0
    }

    fn finish_poll(&self) {
        if self
            .state
            .fetch_and(!REQUEST_TASK_POLLING, Ordering::AcqRel)
            & REQUEST_TASK_READY
            != 0
        {
            self.parent.wake();
        }
    }
}

impl Wake for RequestTaskWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let previous = self.state.fetch_or(REQUEST_TASK_READY, Ordering::AcqRel);
        if previous & (REQUEST_TASK_READY | REQUEST_TASK_POLLING) == 0 {
            self.parent.wake();
        }
    }
}

async fn run_executor_local_node_tasks(
    manifold: impl Future<Output = ()>,
    request_endpoints: impl Future<Output = Result<(), RemoteControlAuthorizationPersistenceFailure>>,
    interface_driver: impl Future<Output = ()>,
) -> Result<(), NodeRunError> {
    // This marker is consumed after the await so the returned future remains `!Send` even if all
    // of its child futures become `Send` in a future refactor.
    let executor_thread = ExecutorThreadAnchor::new();
    let manifold = AssertUnwindSafe(manifold).catch_unwind();
    let request_endpoints = AssertUnwindSafe(request_endpoints).catch_unwind();
    let interface_driver = AssertUnwindSafe(interface_driver).catch_unwind();
    tokio::pin!(manifold, request_endpoints, interface_driver);
    let request_wake = Arc::new(RequestTaskWake::new());
    let request_waker = Waker::from(request_wake.clone());
    // Interface I/O and manifold work form one latency-sensitive pipeline, so every executor turn
    // advances both directly with Tokio's waker. The request runner is independent and commonly
    // dormant; its tagged waker keeps unrelated hot-pipeline wakes from polling it.
    let mut interface_first = true;
    let result = poll_fn(|parent_context| {
        request_wake.parent.register(parent_context.waker());
        let mut request_ready = request_wake.begin_poll();

        macro_rules! poll_child {
            ($child:ident, $context:expr, $panic:expr) => {
                if let Poll::Ready(result) = $child.as_mut().poll($context) {
                    return Poll::Ready(result.map_err(|_| $panic));
                }
            };
        }

        if interface_first {
            poll_child!(
                interface_driver,
                parent_context,
                NodeRunError::InterfaceDriverPanicked
            );
            request_ready |= request_wake.take_ready();
            poll_child!(manifold, parent_context, NodeRunError::ManifoldPanicked);
        } else {
            poll_child!(manifold, parent_context, NodeRunError::ManifoldPanicked);
            request_ready |= request_wake.take_ready();
            poll_child!(
                interface_driver,
                parent_context,
                NodeRunError::InterfaceDriverPanicked
            );
        }
        interface_first = !interface_first;
        request_ready |= request_wake.take_ready();
        if request_ready {
            let mut request_context = Context::from_waker(&request_waker);
            if let Poll::Ready(result) = request_endpoints.as_mut().poll(&mut request_context) {
                return Poll::Ready(match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(failure)) => Err(
                        NodeRunError::RemoteControlAuthorizationPersistenceFailed(failure),
                    ),
                    Err(_) => Err(NodeRunError::RequestEndpointrPanicked),
                });
            }
        }
        request_wake.finish_poll();
        Poll::Pending
    })
    .await;
    executor_thread.finish(result)
}

fn persistence_restored_diagnostic(
    report: &persistence::PersistenceRestoreReport,
) -> Diagnostic<'static> {
    Diagnostic::PersistenceRestored {
        routes: report.routes.seeded_count,
        destination_identities: report.destination_identities.seeded_count,
        tunnels: report.tunnels.seeded_count,
        ratchets: report.ratchets.seeded_count,
        refused: report.refused_total(),
        dropped: report.dropped_total(),
    }
}

fn note_landed_persistence_flush(
    commands: &UnboundedSender<HostCommand>,
    observations: &mut Vec<oneshot::Receiver<()>>,
    trigger: persistence::PersistenceTrigger,
    target: PersistenceFlushTarget,
) {
    let observed = if matches!(trigger, persistence::PersistenceTrigger::Shutdown) {
        let (observed, observation) = oneshot::channel();
        observations.push(observation);
        Some(observed)
    } else {
        None
    };
    let _ignored = commands.send(HostCommand::NotePersistenceFlush {
        cause: trigger.into(),
        target,
        observed,
    });
}

fn note_failed_persistence_flush(
    commands: &UnboundedSender<HostCommand>,
    observations: &mut Vec<oneshot::Receiver<()>>,
    trigger: persistence::PersistenceTrigger,
    target: PersistenceFlushTarget,
    error: &dyn fmt::Display,
) {
    #[cfg(feature = "tracing")]
    tracing::error!(
        target: "prns.runtime",
        event = "persistence_flush_failed",
        cause = trigger.name(),
        persistence_target = target.name(),
        error = %error,
    );
    #[cfg(not(feature = "tracing"))]
    let _ = error;

    let (observed, observation) = oneshot::channel();
    observations.push(observation);
    let _ignored = commands.send(HostCommand::NotePersistenceFlushFailure {
        cause: trigger.into(),
        target,
        observed,
    });
}

fn note_persistence_event(
    commands: &UnboundedSender<HostCommand>,
    observations: &mut Vec<oneshot::Receiver<()>>,
    event: persistence::PersistenceEvent<'_>,
) {
    match event {
        persistence::PersistenceEvent::Flushed { trigger, .. } => note_landed_persistence_flush(
            commands,
            observations,
            trigger,
            PersistenceFlushTarget::RoutingState,
        ),
        persistence::PersistenceEvent::RatchetsFlushed { trigger, .. } => {
            note_landed_persistence_flush(
                commands,
                observations,
                trigger,
                PersistenceFlushTarget::Ratchets,
            );
        }
        persistence::PersistenceEvent::FlushFailed { trigger, error } => {
            note_failed_persistence_flush(
                commands,
                observations,
                trigger,
                PersistenceFlushTarget::RoutingState,
                error,
            );
        }
        persistence::PersistenceEvent::RatchetFlushFailed { trigger, error } => {
            note_failed_persistence_flush(
                commands,
                observations,
                trigger,
                PersistenceFlushTarget::Ratchets,
                error,
            );
        }
    }
}

async fn run_recipe_persistence(
    worker: persistence::PersistenceWorker,
    shutdown: impl Future<Output = ()>,
    commands: UnboundedSender<HostCommand>,
) -> Result<(), NodeRunError> {
    let mut observations = Vec::new();
    let status = worker
        .run(shutdown, |event| {
            note_persistence_event(&commands, &mut observations, event);
        })
        .await;
    for observation in observations {
        if observation.await.is_err() {
            return Err(NodeRunError::PersistenceWorkerStopped);
        }
    }
    match status {
        persistence::PersistenceFlushStatus::Landed => Ok(()),
        persistence::PersistenceFlushStatus::Failed => Err(NodeRunError::PersistenceFailed),
        persistence::PersistenceFlushStatus::NodeStopped => {
            Err(NodeRunError::PersistenceWorkerStopped)
        }
    }
}

impl<St, R, F, S: StorageLayout, C> PrnsNode<St, R, F, S, crate::runtime::OsEntropySource, C>
where
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
    C: prns_runtime::runtime::RemoteControlHostControls,
{
    /// Stand a node up from `recipe` on the storage layout it names: assemble the engine (transport role, destinations, the request endpoints), then let the recipe's `interfaces` intent attach the node's edges through its own handle. Only [`run`](Self::run) awaits.
    pub fn new<'a, D, I, P>(recipe: PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>) -> Self
    where
        D: IntoIterator<Item = PreConfiguredDestination<'a>>,
        I: AttachIntent,
        P: persistence::PersistenceIntent,
    {
        Self::new_with_handle(|_| recipe)
    }

    pub fn new_with_handle<'a, D, I, P, B>(build_recipe: B) -> Self
    where
        D: IntoIterator<Item = PreConfiguredDestination<'a>>,
        I: AttachIntent,
        P: persistence::PersistenceIntent,
        B: FnOnce(PrnsNodeHandle) -> PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
    {
        Self::assemble_with_host(
            build_recipe,
            crate::runtime::TokioHandleEntropy::new(),
            |persistence| {
                TokioHost::start_at(
                    persistence
                        .map(persistence::NodePersistence::timeline_origin)
                        .unwrap_or_else(persistence::wall_clock_timeline_origin),
                )
            },
        )
    }
}

impl<St, R, F, S: StorageLayout, E: EntropySource, C> PrnsNode<St, R, F, S, E, C>
where
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
    C: prns_runtime::runtime::RemoteControlHostControls,
{
    /// Constructs a node with an explicitly owned host. Its timeline must agree with any
    /// restored persistence. Handle/interface randomness and path IDs remain OS-backed.
    pub fn new_with_host<'a, D, I, P>(
        recipe: PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
        host: TokioHost<E>,
    ) -> Self
    where
        D: IntoIterator<Item = PreConfiguredDestination<'a>>,
        I: AttachIntent,
        P: persistence::PersistenceIntent,
    {
        Self::new_with_handle_and_host(|_| recipe, host)
    }

    /// Like [`Self::new_with_host`], with access to the handle while constructing the recipe.
    pub fn new_with_handle_and_host<'a, D, I, P, B>(build_recipe: B, host: TokioHost<E>) -> Self
    where
        D: IntoIterator<Item = PreConfiguredDestination<'a>>,
        I: AttachIntent,
        P: persistence::PersistenceIntent,
        B: FnOnce(PrnsNodeHandle) -> PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
    {
        Self::new_with_entropy_sources(
            build_recipe,
            host,
            crate::runtime::TokioHandleEntropy::new(),
        )
    }

    /// Selects every node-owned entropy provider before the recipe or interfaces can use them.
    /// The host owns the timeline and engine stream; `handle_entropy` owns the shared
    /// handle/interface stream and fallible path-ID provider. No provider is replaced at runtime.
    pub fn new_with_entropy_sources<'a, D, I, P, B>(
        build_recipe: B,
        host: TokioHost<E>,
        handle_entropy: crate::runtime::TokioHandleEntropy,
    ) -> Self
    where
        D: IntoIterator<Item = PreConfiguredDestination<'a>>,
        I: AttachIntent,
        P: persistence::PersistenceIntent,
        B: FnOnce(PrnsNodeHandle) -> PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
    {
        Self::assemble_with_host(build_recipe, handle_entropy, |_| host)
    }

    fn assemble_with_host<'a, D, I, P, B>(
        build_recipe: B,
        handle_entropy: crate::runtime::TokioHandleEntropy,
        host: impl FnOnce(Option<&persistence::NodePersistence>) -> TokioHost<E>,
    ) -> Self
    where
        D: IntoIterator<Item = PreConfiguredDestination<'a>>,
        I: AttachIntent,
        P: persistence::PersistenceIntent,
        B: FnOnce(PrnsNodeHandle) -> PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
    {
        let (manifold_wake_tx, manifold_wake_rx) = manifold_driver::manifold_wake();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (local_commands, local_command_rx) =
            manifold_driver::local_command_lane(LOCAL_COMMAND_DEPTH);
        let (iface_build_tx, iface_build_rx) = mpsc::unbounded_channel();
        let (remote_control_controller_grants, remote_control_controller_grants_rx) =
            remote_control_controller_grant_lane();
        let (remote_control_target_accesses, remote_control_target_accesses_rx) =
            remote_control_target_access_lane();

        let handle = PrnsNodeHandle {
            commands: command_tx,
            ids: Arc::new(AtomicU64::new(0)),
            attachment_epochs: Arc::new(AtomicU64::new(0)),
            manifold_wake: manifold_wake_tx,
            iface_build: iface_build_tx,
            interfaces: Arc::new(Mutex::new(HashMap::new())),
            store: InterfaceStore::new(),
            resource_admission: super::resource_admission::ResourceAdmissionRegistry::default(),
            entropy: handle_entropy,
            timing_oracle: Arc::new(Mutex::new(None)),
            remote_control_controller_grants,
            remote_control_target_accesses,
        };
        let (node, interfaces, persistence_intent) =
            prns_runtime::runtime::placement::assemble_node_with_interface_watch(
                build_recipe(handle.clone()),
                crate::remote_control::RemoteControlInterfaceWatchSupport::RuntimeSnapshots,
            );
        let node_persistence =
            persistence::PersistenceIntent::into_node_persistence(persistence_intent);
        interfaces.attach(&handle);

        PrnsNode {
            local_commands: Some(local_commands),
            handle,
            host: host(node_persistence.as_ref()),
            node,
            manifold_wake: manifold_wake_rx,
            command_rx,
            local_command_rx,
            remote_control_controller_grants_rx,
            remote_control_target_accesses_rx,
            iface_build_rx,
            accepted_announce_observer: None,
            #[cfg(feature = "link-diagnostics")]
            handshake_egress_observer: None,
            crypto_pool: CryptoPoolConfig::host_default(),
            interface_arbitration: InterfaceArbitration::TokioFair,
            scheduler_policy: SchedulerPolicy::production(),
            persistence: node_persistence,
        }
    }

    pub fn with_non_routing_identity(
        mut self,
        secret: Zeroizing<[u8; IDENTITY_SECRET_KEY_LEN]>,
    ) -> Result<Self, NonRoutingIdentityError> {
        let identity = self
            .node
            .engine
            .hold_identity(secret)
            .map_err(NonRoutingIdentityError::Hold)?;
        self.node
            .engine
            .set_non_routing_identity(&identity)
            .map_err(NonRoutingIdentityError::Configure)?;
        Ok(self)
    }

    pub fn with_shared_instance_identity(
        self,
        secret: Zeroizing<[u8; IDENTITY_SECRET_KEY_LEN]>,
    ) -> Result<Self, SharedInstanceIdentityError> {
        self.with_non_routing_identity(secret)
    }

    #[must_use]
    pub fn with_protocol_policy(mut self, policy: crate::engine::EngineProtocolPolicy) -> Self {
        self.node.engine.set_protocol_policy(policy);
        self
    }

    pub fn register_preconfigured_destination<'a>(
        &mut self,
        destination: PreConfiguredDestination<'a>,
    ) -> Result<DestinationHash, ConfigurePreconfiguredDestinationError> {
        configure_preconfigured_destination::<St, R, S>(&mut self.node.engine, destination)
    }

    pub fn allow_requester(
        &mut self,
        destination: &DestinationHash,
        path: &str,
        identity: IdentityHash,
    ) -> Result<(), RequestHandlerError> {
        self.node
            .engine
            .allow_requester(destination, path, identity)
    }

    pub fn register_request_route<Route>(
        &mut self,
        destination: &DestinationHash,
    ) -> Result<(), RegisterRequestEndpointError>
    where
        Route: RequestEndpoint<St>,
    {
        self.node
            .engine
            .register_request_handler(
                destination,
                Route::ENDPOINT_ID,
                Route::POLICY.engine_policy(),
            )
            .map_err(RegisterRequestEndpointError::Registration)?;
        for identity in Route::POLICY.seed_list() {
            self.node
                .engine
                .allow_requester(destination, Route::ENDPOINT_ID, *identity)
                .map_err(RegisterRequestEndpointError::Seed)?;
        }
        Ok(())
    }

    pub fn register_request_path(
        &mut self,
        destination: &DestinationHash,
        path: &str,
        policy: RequestPolicy,
    ) -> Result<(), TablePushError> {
        self.node
            .engine
            .register_request_handler(destination, path, policy)
    }

    #[must_use]
    pub fn with_accepted_announce_observer(
        mut self,
        observer: impl for<'a> FnMut(AnnounceObservation<'a>) + Send + 'static,
    ) -> Self {
        self.accepted_announce_observer = Some(Box::new(observer));
        self
    }

    /// Opt-in bounded Link diagnostics. Callbacks must not block and return
    /// whether their independent sink admitted the event. Neither callback
    /// proves physical transmission or application delivery.
    #[cfg(feature = "link-diagnostics")]
    #[must_use]
    pub fn with_link_handshake_diagnostics(
        mut self,
        core: crate::engine::LinkHandshakeObserver,
        egress: crate::runtime::EgressHandshakeObserver,
    ) -> Self {
        self.node.engine.set_link_handshake_observer(Some(core));
        self.handshake_egress_observer = Some(egress);
        self
    }

    #[must_use]
    pub fn clock(&self) -> TokioClock {
        self.host.clock()
    }

    /// Override how this node runs its asymmetric crypto. Defaults to `CryptoPoolConfig::host_default` (pooled on capable hosts, inline on mobile).
    #[must_use]
    pub fn with_crypto_pool(mut self, crypto_pool: CryptoPoolConfig) -> Self {
        self.crypto_pool = crypto_pool;
        self
    }

    /// Selects this node's interface-driver readiness arbitration before execution.
    #[must_use]
    pub fn with_interface_arbitration(mut self, arbitration: InterfaceArbitration) -> Self {
        self.interface_arbitration = arbitration;
        self
    }

    #[cfg(feature = "scheduler-tuning")]
    #[must_use]
    pub fn with_scheduler_policy(mut self, scheduler_policy: SchedulerPolicy) -> Self {
        self.scheduler_policy = scheduler_policy;
        self
    }

    /// A `Send + Clone` handle for other tasks or threads to drive the node while
    /// [`run`](Self::run) or [`run_until`](Self::run_until) owns the executor-local loop. The run
    /// future deliberately keeps its engine, manifold, interface driver, and request runner on one
    /// executor thread; only this handle and explicit worker jobs cross thread boundaries.
    #[must_use]
    pub fn handle(&self) -> PrnsNodeHandle {
        self.handle.clone()
    }

    /// Takes the node's one executor-local command producer.
    ///
    /// The returned handle must remain in the same task as [`run`](Self::run) or
    /// [`run_until`](Self::run_until). A node exposes exactly one so the lane remains SPSC.
    pub fn take_local_handle(&mut self) -> Option<PrnsNodeLocalHandle> {
        self.local_commands
            .take()
            .map(|commands| PrnsNodeLocalHandle {
                commands: std::cell::RefCell::new(commands),
                ids: self.handle.ids.clone(),
                next_id: std::cell::Cell::new(0),
                end_id: std::cell::Cell::new(0),
                local: std::marker::PhantomData,
            })
    }

    #[must_use]
    pub const fn remote_control_identities(&self) -> Option<&RemoteControlNodeIdentities> {
        self.node.remote_control.identities()
    }

    #[must_use]
    pub const fn remote_control_target_endpoint(&self) -> Option<RemoteControlEndpoint> {
        self.node.remote_control.target_endpoint()
    }

    pub fn issue(&self, command: PrnsCommand) -> Option<CommandId> {
        self.handle.issue(command)
    }

    pub async fn send_single_packet(
        &self,
        destination: DestinationHash,
        data: &[u8],
    ) -> Result<PacketReceiptDelivered, SendError<SendSinglePacketFailure>> {
        self.handle.send_single_packet(destination, data).await
    }

    pub async fn send_plain_packet(
        &self,
        destination: DestinationHash,
        data: &[u8],
    ) -> Result<(), SendError<SendPlainPacketFailure>> {
        self.handle.send_plain_packet(destination, data).await
    }

    pub async fn send_group_packet(
        &self,
        destination: DestinationHash,
        data: &[u8],
    ) -> Result<(), SendError<SendGroupFailure>> {
        self.handle.send_group_packet(destination, data).await
    }

    pub async fn establish_link(
        &self,
        destination: DestinationHash,
    ) -> Result<LinkId, SendError<EstablishLinkFailure>> {
        self.handle.establish_link(destination).await
    }

    pub async fn establish_link_with_rtt(
        &self,
        destination: DestinationHash,
    ) -> Result<LinkEstablished, SendError<EstablishLinkFailure>> {
        self.handle.establish_link_with_rtt(destination).await
    }

    pub fn respond_packed(&self, responder: RespondToken, packed: &[u8]) -> Option<RttMillis> {
        self.handle.respond_packed(responder, packed)
    }

    pub fn close_link(&self, link_id: LinkId) -> bool {
        self.handle.close_link(link_id)
    }

    /// Drive the node until it stops (in practice forever).
    ///
    /// Dropping or cancelling this future cannot perform asynchronous cleanup. Call
    /// [`run_until`](Self::run_until) when recipe-managed persistence must land a final
    /// state and ratchet flush.
    pub async fn run(self) -> Result<(), NodeRunError>
    where
        C: prns_runtime::runtime::RemoteControlHostControls
            + prns_runtime::runtime::RemoteControlAppMessages<St>,
    {
        self.run_with_proof_decider(|_| false).await
    }

    /// Drive the node with the synchronous application decision used by destinations
    /// configured with [`ProofStrategy::ProveIf`](crate::routing::ProofStrategy::ProveIf).
    ///
    /// The closure is kept in the run future and consulted inline after delivery is
    /// journaled. Prns allocates no policy table or per-packet decision state; capture a
    /// shared handle to caller-owned state when proof policy must change at runtime.
    /// [`run`](Self::run) keeps the default posture of declining every request.
    pub async fn run_with_proof_decider<P>(self, should_prove: P) -> Result<(), NodeRunError>
    where
        P: FnMut(&ProofRequest) -> bool,
        C: prns_runtime::runtime::RemoteControlHostControls
            + prns_runtime::runtime::RemoteControlAppMessages<St>,
    {
        self.run_until_with_proof_decider(core::future::pending::<()>(), should_prove)
            .await
    }

    /// Drive the node until `shutdown` resolves, then finish recipe-managed persistence
    /// before returning.
    ///
    /// The manifold and request runner stay active while the persistence worker takes
    /// and commits its final state and ratchet snapshots. Successful shutdown flushes,
    /// or a terminal persistence failure, reach the recipe's `on_event` callback before
    /// this method returns.
    pub async fn run_until(self, shutdown: impl Future<Output = ()>) -> Result<(), NodeRunError>
    where
        C: prns_runtime::runtime::RemoteControlHostControls
            + prns_runtime::runtime::RemoteControlAppMessages<St>,
    {
        self.run_until_with_proof_decider(shutdown, |_| false).await
    }

    /// [`run_until`](Self::run_until) with a synchronous application proof decision.
    pub async fn run_until_with_proof_decider<P>(
        mut self,
        shutdown: impl Future<Output = ()>,
        should_prove: P,
    ) -> Result<(), NodeRunError>
    where
        P: FnMut(&ProofRequest) -> bool,
        C: prns_runtime::runtime::RemoteControlHostControls
            + prns_runtime::runtime::RemoteControlAppMessages<St>,
    {
        let restored = match self.persistence.take() {
            Some(node_persistence) => {
                let report = node_persistence.restore(&mut self);
                Some((node_persistence, report))
            }
            None => None,
        };
        let PrnsNode {
            handle,
            local_commands: _,
            host,
            node,
            manifold_wake,
            command_rx,
            local_command_rx,
            mut remote_control_controller_grants_rx,
            mut remote_control_target_accesses_rx,
            iface_build_rx,
            mut accepted_announce_observer,
            #[cfg(feature = "link-diagnostics")]
            handshake_egress_observer,
            crypto_pool,
            scheduler_policy,
            interface_arbitration,
            persistence: _,
        } = self;
        let AssembledNode {
            engine,
            mut remote_control,
            controls,
            state,
            mut on_event,
            request_endpoints: _,
        } = node;
        let (save_on_learn, persistence_worker, authorization_persistence, restore_diagnostic) =
            match restored {
                Some((node_persistence, report)) => {
                    let (save_on_learn, wiring) = persistence::SaveOnLearn::channel();
                    let worker = node_persistence
                        .worker(handle.clone())
                        .with_save_on_learn(wiring)
                        .with_flush_failure_policy(persistence::FlushFailurePolicy::Exit);
                    let authorization_persistence =
                        worker.remote_control_authorization_persistence();
                    (
                        Some(save_on_learn),
                        Some(worker),
                        Some(authorization_persistence),
                        Some(persistence_restored_diagnostic(&report)),
                    )
                }
                None => (None, None, None, None),
            };
        let (remote_control_pairing_persistence, mut remote_control_pairing_persistence_rx) =
            remote_control_pairing_persistence_lane();
        let egress = Egress::new(std::vec::Vec::new());
        #[cfg(feature = "link-diagnostics")]
        let egress = {
            let mut egress = egress;
            egress.set_handshake_observer(handshake_egress_observer);
            egress
        };
        let store = handle.store.clone();
        let (req_tx, req_rx) = mpsc::channel(REQUEST_QUEUE_DEPTH);
        let interface_watches = super::super::interface_watch::InterfaceWatchRegistry::default();
        let admission_decider = handle.resource_admission.clone();
        let admission_cleanup = handle.resource_admission.clone();
        let manifold = async {
            if let Some(diagnostic) = restore_diagnostic {
                let event = PrnsEvent::Diagnostic(diagnostic);
                #[cfg(feature = "tracing")]
                super::super::tracing_events::emit(&event);
                on_event(event, &state);
            }
            manifold_driver::run_executor_local_with_store_and_deciders(
                engine,
                host,
                manifold_driver::ManifoldWiring {
                    interfaces: std::vec::Vec::new(),
                    ifacs: std::vec::Vec::new(),
                    wake: manifold_wake,
                    inbound_lanes: std::vec::Vec::new(),
                    commands: command_rx,
                    egress,
                },
                local_command_rx,
                |journaled| {
                    remote_control_pairing_persistence.observe(&journaled);
                    if let Journaled::LinkClosed { link_id, .. } = &journaled {
                        admission_cleanup.remove(*link_id);
                        interface_watches.cancel_link(*link_id);
                    }
                    notify_accepted_announce(&mut accepted_announce_observer, &journaled);
                    let event = PrnsEvent::from(journaled);
                    if let Some(save_on_learn) = &save_on_learn {
                        save_on_learn.observe(&event);
                    }
                    #[cfg(feature = "tracing")]
                    super::super::tracing_events::emit(&event);
                    if let PrnsEvent::Message(Message::Request {
                        destination,
                        link_id,
                        request_id,
                        requester,
                        path_hash,
                        requested_at,
                        rtt,
                        data,
                    }) = &event
                    {
                        let _ = req_tx.try_send(RunnerRequest {
                            destination: *destination,
                            link_id: *link_id,
                            request_id: *request_id,
                            requester: *requester,
                            path_hash: *path_hash,
                            requested_at: *requested_at,
                            rtt: *rtt,
                            data: data.to_vec(),
                        });
                    }
                    on_event(event, &state);
                },
                store,
                crypto_pool,
                scheduler_policy,
                crate::manifold::AppDeciders {
                    should_prove,
                    should_accept_resource: move |offer| admission_decider.permits(offer),
                },
            )
            .await;
        };
        let driver_commands = handle.commands.clone();
        let driver_interfaces = handle.interfaces.clone();
        let node_tasks = run_executor_local_node_tasks(
            manifold,
            run_router::<St, C, R>(
                &state,
                &controls,
                &mut remote_control,
                req_rx,
                &interface_watches,
                RemoteControlAuthorizationRuntime {
                    controller_grants: &mut remote_control_controller_grants_rx,
                    target_accesses: &mut remote_control_target_accesses_rx,
                    pairing_persistence: &mut remote_control_pairing_persistence_rx,
                    persistence: authorization_persistence.as_ref(),
                },
                handle.clone(),
            ),
            drive_interfaces_with_arbitration(
                std::vec::Vec::new(),
                iface_build_rx,
                driver_commands,
                driver_interfaces,
                interface_arbitration,
            ),
        );
        match persistence_worker {
            None => {
                tokio::pin!(node_tasks, shutdown);
                tokio::select! {
                    biased;
                    result = &mut node_tasks => result,
                    () = &mut shutdown => Ok(()),
                }
            }
            Some(worker) => {
                let persistence = run_recipe_persistence(worker, shutdown, handle.commands.clone());
                tokio::pin!(node_tasks, persistence);
                tokio::select! {
                    biased;
                    result = &mut node_tasks => result,
                    result = &mut persistence => result,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
