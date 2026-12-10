//! The identity runtime's driver for the group service. It keeps the local
//! attachments and, while a host is attached, one set of endpoints, ingress
//! queues and a runner for each active identity.
mod announcements;
#[cfg(feature = "contact-card")]
mod contact;
#[cfg(all(test, unix))]
mod tests;

pub(crate) use announcements::AnnouncementHealth;

use super::{
    effects::{Effect, EffectDiagnostics, EffectFailure, Task},
    transport, CatalogKeyLease, DispatchLease, HostServiceScope, HostServiceScopeError,
    NetworkAttachError, NetworkContext, RouteRegistration, ServiceCommand,
};
use crate::groups::{self as local, LocalGroups, LocalGroupsError, Submission, GROUP_SERVICE};
use crate::{MAX_IDENTITIES, SERVICES};
use prns_groups as groups;
use prns_host_runtime::service_registration::{
    staged_service_registration, IdentitySecretKey, ServiceEndpoint, ServiceLifecycleError,
};
use prns_identities::{announces, owned};
use prns_identities_core as core;
use prns_identities_runtime as runtime;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context as TaskContext, Waker},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

/// First wait between checks that a paused endpoint has drained.
const DRAIN_FIRST_WAIT: Duration = Duration::from_millis(10);
/// Longest wait between drain checks.
const DRAIN_MAX_WAIT: Duration = Duration::from_secs(1);
/// How long an endpoint may take to drain before retirement fails.
const DRAIN_DEADLINE: Duration = Duration::from_secs(60);

/// Why the group service reports itself unavailable to the identity runtime.
/// Each reason has a fixed code in `ServiceFailure::Unavailable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum GroupUnavailableReason {
    /// No host is attached; networking is off.
    NetworkDetached = 1,
    /// The endpoints, runner or announcements on the host failed.
    Carrier = 2,
    /// The catalog lists a service other than groups.
    UnsupportedService = 3,
    /// The group dependencies are still being read; try again.
    Observing = 4,
    /// The identity runtime refused the work.
    RuntimeRefused = 5,
    /// The carrier options are invalid.
    Configuration = 6,
}
impl GroupUnavailableReason {
    pub const fn code(self) -> u16 {
        self as u16
    }

    pub const fn from_code(code: u16) -> Option<Self> {
        match code {
            1 => Some(Self::NetworkDetached),
            2 => Some(Self::Carrier),
            3 => Some(Self::UnsupportedService),
            4 => Some(Self::Observing),
            5 => Some(Self::RuntimeRefused),
            6 => Some(Self::Configuration),
            _ => None,
        }
    }

    const fn failure(self) -> core::ServiceFailure {
        core::ServiceFailure::Unavailable(self.code())
    }
}

impl LocalGroupsError {
    fn service_failure(&self) -> core::ServiceFailure {
        match self {
            Self::NetworkDetached => GroupUnavailableReason::NetworkDetached.failure(),
            Self::UnsupportedService(_) => GroupUnavailableReason::UnsupportedService.failure(),
            Self::Observing => GroupUnavailableReason::Observing.failure(),
            Self::Runtime(_) => GroupUnavailableReason::RuntimeRefused.failure(),
            Self::Capacity | Self::Allocation => core::ServiceFailure::CapacityExceeded,
            Self::Store(_) | Self::Schema(_) | Self::Observation(_) => {
                core::ServiceFailure::StorageUnavailable
            }
        }
    }
}

/// The limits of one identity's carrier on the host. The transport validates
/// its own frame, queue and deadline limits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CarrierLimits {
    pub operations: usize,
    pub outgoing_links: usize,
    pub sync: transport::Limits,
    pub enrollment: transport::enrollment::Limits,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DriverOptions {
    pub carrier: CarrierLimits,
    pub policy: groups::SyncPolicy,
    /// The announce interval for identities without saved settings.
    pub announce_interval: announces::Interval,
}
impl DriverOptions {
    pub(crate) fn validate(self) -> Result<Self, GroupDriverError> {
        HostServiceScope::validate_capacity(self.carrier.operations, self.carrier.outgoing_links)
            .map_err(NetworkAttachError::Scope)?;
        if !self.policy.is_valid()
            || self.carrier.outgoing_links == 0
            || self.carrier.outgoing_links > super::MAX_OUTGOING_LINKS
        {
            return Err(GroupDriverError::InvalidOptions);
        }
        transport::destination_config(self.carrier.sync).map_err(NetworkAttachError::Transport)?;
        transport::enrollment::destination_config(self.carrier.enrollment)
            .map_err(NetworkAttachError::Transport)?;
        announces::Settings {
            interval: self.announce_interval,
        }
        .validate()
        .map_err(|_| GroupDriverError::InvalidOptions)?;
        self.service_resources()?;
        Ok(self)
    }

    /// What the carrier can send, for group profiles.
    pub(crate) fn profile_support(self) -> Result<groups::ProfileSupport, GroupDriverError> {
        let wire = self
            .carrier
            .sync
            .max_envelope_bytes()
            .map_err(NetworkAttachError::Transport)?;
        let enrollment = self
            .carrier
            .enrollment
            .max_application_frame_bytes()
            .map_err(NetworkAttachError::Transport)?;
        groups::ProfileSupport::new(wire, enrollment).map_err(|_| GroupDriverError::InvalidOptions)
    }

    /// The group client must accept the largest job the carrier can hand it.
    pub(crate) fn check_client_limits(
        self,
        limits: groups::ClientLimits,
    ) -> Result<(), GroupDriverError> {
        limits
            .validate()
            .map_err(|_| GroupDriverError::InvalidOptions)?;
        let payload = self.carrier.sync.max_frame_bytes.max(
            self.carrier
                .enrollment
                .max_application_frame_bytes()
                .map_err(NetworkAttachError::Transport)?,
        );
        let payload = u64::try_from(payload).map_err(|_| GroupDriverError::InvalidOptions)?;
        let required = groups::ClientLimits::required_job_bytes(payload)
            .map_err(|_| GroupDriverError::InvalidOptions)?;
        if limits.max_job_bytes < required {
            return Err(GroupDriverError::InvalidOptions);
        }
        Ok(())
    }

    fn service_resources(self) -> Result<runtime::Resources, GroupDriverError> {
        let queue_slots = self
            .carrier
            .sync
            .inbound_jobs
            .checked_add(self.carrier.enrollment.inbound_jobs)
            .and_then(|value| value.checked_add(self.carrier.operations))
            .and_then(|value| value.checked_add(1))
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(GroupDriverError::InvalidOptions)?;
        Ok(runtime::Resources {
            held_keys: 0,
            destinations: 2,
            request_handlers: 2,
            links: u32::try_from(self.carrier.outgoing_links)
                .map_err(|_| GroupDriverError::InvalidOptions)?,
            queue_slots,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum GroupDriverError {
    #[error("the local group service failed")]
    Local(#[source] LocalGroupsError),
    #[error("the announce schedule failed")]
    Announce(#[source] announces::Error<prns_identities::Error>),
    #[error("the host attachment failed")]
    Network(#[source] NetworkAttachError),
    #[error("the endpoint registration could not be prepared: {0:?}")]
    Registration(prns_host_runtime::HostStartError),
    #[error("the identity runtime refused the plan")]
    Runtime(#[source] runtime::Fault),
    #[error("a host effect failed")]
    Effect(#[source] Arc<EffectFailure>),
    #[error("the carrier options are invalid")]
    InvalidOptions,
    #[error("a host is already attached, or endpoints are still active")]
    AlreadyAttached,
    #[error("the worker closed before running the request")]
    WorkerClosing,
    #[error("the activation has no resources")]
    MissingOwner,
    #[error("the activation belongs to another key or identity")]
    WrongOwner,
    #[cfg(feature = "contact-card")]
    #[error("the contact card could not be made")]
    Contact(#[source] prns_identities::contact_card::IssueError),
}
impl GroupDriverError {
    fn service_failure(&self) -> core::ServiceFailure {
        match self {
            Self::Local(error) => error.service_failure(),
            Self::Runtime(_) => GroupUnavailableReason::RuntimeRefused.failure(),
            Self::InvalidOptions => GroupUnavailableReason::Configuration.failure(),
            Self::Announce(_)
            | Self::Network(_)
            | Self::Registration(_)
            | Self::Effect(_)
            | Self::AlreadyAttached
            | Self::WorkerClosing
            | Self::MissingOwner
            | Self::WrongOwner => GroupUnavailableReason::Carrier.failure(),
            #[cfg(feature = "contact-card")]
            Self::Contact(_) => GroupUnavailableReason::Carrier.failure(),
        }
    }
}
impl From<LocalGroupsError> for GroupDriverError {
    fn from(error: LocalGroupsError) -> Self {
        Self::Local(error)
    }
}
impl From<NetworkAttachError> for GroupDriverError {
    fn from(error: NetworkAttachError) -> Self {
        Self::Network(error)
    }
}
impl From<runtime::Fault> for GroupDriverError {
    fn from(error: runtime::Fault) -> Self {
        Self::Runtime(error)
    }
}

/// A failure of the group service as the identity catalog reports it. The
/// cause chain names the layer that failed.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct GroupServiceError(Box<GroupDriverError>);
impl GroupServiceError {
    /// The classification the identity runtime records for this failure.
    pub fn service_failure(&self) -> core::ServiceFailure {
        self.0.service_failure()
    }
}
impl From<GroupDriverError> for GroupServiceError {
    fn from(error: GroupDriverError) -> Self {
        Self(Box::new(error))
    }
}
impl From<LocalGroupsError> for GroupServiceError {
    fn from(error: LocalGroupsError) -> Self {
        GroupDriverError::Local(error).into()
    }
}
impl From<runtime::Fault> for GroupServiceError {
    fn from(error: runtime::Fault) -> Self {
        GroupDriverError::Runtime(error).into()
    }
}

/// What one activation holds on the host.
struct Resources {
    owner: runtime::OwnerToken,
    dispatch: DispatchLease,
    key: Option<CatalogKeyLease>,
    identity: Option<core::IdentityReference>,
    #[cfg(feature = "contact-card")]
    contact: contact::Advertisement,
    route: Option<RouteRegistration>,
    queues: Option<(
        mpsc::Receiver<transport::RequestJob>,
        mpsc::Receiver<transport::enrollment::RequestJob>,
    )>,
    endpoints: Option<[ServiceEndpoint; 2]>,
    registration: Option<Task>,
    runner: Option<Task>,
    start: Option<oneshot::Sender<runtime::NetworkPermit>>,
    stop: Option<watch::Sender<bool>>,
    retirement: Option<Task>,
    ingress_ready: Arc<AtomicBool>,
    opened: bool,
    quiesced: bool,
    failure: Option<Arc<EffectFailure>>,
}
impl Resources {
    fn new(dispatch: DispatchLease) -> Self {
        Self {
            owner: dispatch.owner(),
            dispatch,
            key: None,
            identity: None,
            #[cfg(feature = "contact-card")]
            contact: contact::Advertisement::default(),
            route: None,
            queues: None,
            endpoints: None,
            registration: None,
            runner: None,
            start: None,
            stop: None,
            retirement: None,
            ingress_ready: Arc::new(AtomicBool::new(false)),
            opened: false,
            quiesced: false,
            failure: None,
        }
    }

    fn fence(&mut self) {
        if let Some(route) = &self.route {
            route.scope().fence();
        }
        if let Some(stop) = &self.stop {
            stop.send_replace(true);
        }
        self.start.take();
    }
}

/// The group service's driver. These slots own the tasks, endpoints and keys;
/// the identity runtime stays the only lifecycle and admission authority.
pub(crate) struct GroupDriver {
    local: LocalGroups,
    network: Option<NetworkContext>,
    diagnostics: EffectDiagnostics,
    announcements: announcements::Announcements,
    submission: Submission,
    options: DriverOptions,
    wake: Waker,
    owners: Vec<Resources>,
}
impl GroupDriver {
    /// A driver with no host attached. Activation fails until `attach`.
    pub(crate) fn new(
        local: LocalGroups,
        commands: owned::Commands<ServiceCommand>,
        options: DriverOptions,
        health: AnnouncementHealth,
        wake: Waker,
    ) -> Result<Self, GroupDriverError> {
        let options = options.validate()?;
        options.check_client_limits(local.submission_state().input_limits())?;
        let mut owners = Vec::new();
        owners
            .try_reserve_exact(MAX_IDENTITIES)
            .map_err(|_| NetworkAttachError::Allocation)?;
        let submission = local.submission(commands);
        let announcements = announcements::Announcements::open(local.stores_root(), health)?;
        Ok(Self {
            local,
            network: None,
            diagnostics: EffectDiagnostics::default(),
            announcements,
            submission,
            options,
            wake,
            owners,
        })
    }

    fn network(&self) -> Result<&NetworkContext, GroupDriverError> {
        self.network
            .as_ref()
            .ok_or(LocalGroupsError::NetworkDetached.into())
    }

    pub(crate) fn attach(&mut self, network: NetworkContext) -> Result<(), GroupDriverError> {
        if !self.owners.is_empty() || self.network.is_some() {
            return Err(GroupDriverError::AlreadyAttached);
        }
        self.diagnostics = network.diagnostics();
        self.network = Some(network);
        self.announcements.attached();
        self.wake.wake_by_ref();
        Ok(())
    }

    pub(crate) fn detach(&mut self) -> Result<(), GroupDriverError> {
        if !self.owners.is_empty() {
            return Err(NetworkAttachError::NotDrained.into());
        }
        self.announcements.detach();
        self.network.take();
        Ok(())
    }

    fn index(&self, owner: runtime::OwnerToken) -> Result<usize, GroupDriverError> {
        self.owners
            .iter()
            .position(|entry| entry.owner == owner)
            .ok_or(GroupDriverError::MissingOwner)
    }

    fn reference(scope: runtime::Scope) -> core::IdentityReference {
        local::reference(scope.identity)
    }

    /// Retire one activation's endpoints. `Ok(false)` means a task is still
    /// running and the identity runtime will poll again.
    fn cleanup(&mut self, index: usize) -> Result<bool, GroupDriverError> {
        if self.announcements.pending(self.owners[index].owner) {
            return Ok(false);
        }
        let network = self.network.clone();
        let entry = &mut self.owners[index];
        entry.fence();
        #[cfg(feature = "contact-card")]
        if let Some(publication) = &mut entry.contact.task {
            if publication.task.poll(&self.wake).is_none() {
                return Ok(false);
            }
        }
        // A cancelled caller cannot hide an accepted registration: both
        // endpoint tokens were kept before the first host command.
        for task in [&mut entry.registration, &mut entry.runner]
            .into_iter()
            .flatten()
        {
            if task.poll(&self.wake).is_none() {
                return Ok(false);
            }
        }
        if entry.retirement.is_none() {
            if let (Some(route), Some(endpoints), Some(key)) =
                (&entry.route, &entry.endpoints, &entry.key)
            {
                let network = network.as_ref().ok_or(LocalGroupsError::NetworkDetached)?;
                entry.retirement = Some(Task::spawn(
                    network,
                    entry.owner,
                    Effect::Retirement,
                    retire(route.scope().clone(), endpoints.clone(), key.clone()),
                ));
            }
        }
        if let Some(task) = &mut entry.retirement {
            match task.poll(&self.wake) {
                None => return Ok(false),
                Some(Err(error)) => {
                    entry.retirement = None;
                    entry.failure = Some(error.clone());
                    return Err(GroupDriverError::Effect(error));
                }
                Some(Ok(())) => (),
            }
        }
        if let Some(route) = &mut entry.route {
            route.finish()?;
        }
        entry.route = None;
        entry.queues = None;
        entry.endpoints = None;
        entry.registration = None;
        entry.runner = None;
        entry.retirement = None;
        entry.quiesced = true;
        Ok(true)
    }

    fn preflight_inner(
        &mut self,
        scope: runtime::Scope,
        plan: &runtime::ActivationPlan<SERVICES>,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::Resources>>, GroupDriverError> {
        let network = self.network()?.clone();
        let index = self.index(scope.owner)?;
        let identity = Self::reference(scope);
        let entry = &mut self.owners[index];
        if entry.key.as_ref().is_none_or(|key| {
            key.material().identity_hash().as_bytes() != identity.public_hash.as_bytes()
        }) {
            return Err(GroupDriverError::WrongOwner);
        }
        entry.identity = Some(identity);
        if plan.services.iter().any(Option::is_some) {
            network
                .host()
                .service_client()
                .map_err(NetworkAttachError::Host)?;
            match self.local.dependency(identity) {
                Ok(_) => (),
                Err(LocalGroupsError::Observing) => return Ok(runtime::Progress::Pending),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(runtime::Progress::Complete(runtime::Evidence {
            scope,
            value: plan.total()?,
        }))
    }

    fn prepare_service_inner(
        &mut self,
        scope: runtime::Scope,
        plan: runtime::ServicePlan,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::PreparedService>>, GroupDriverError>
    {
        if plan.service != GROUP_SERVICE {
            return Err(LocalGroupsError::UnsupportedService(plan.service).into());
        }
        let network = self.network()?.clone();
        let index = self.index(scope.owner)?;
        if self.owners[index].registration.is_none() {
            self.start_registration(&network, index, scope.owner)?;
        }
        let entry = &mut self.owners[index];
        match entry
            .registration
            .as_mut()
            .ok_or(GroupDriverError::MissingOwner)?
            .poll(&self.wake)
        {
            None => Ok(runtime::Progress::Pending),
            Some(Err(error)) => Err(GroupDriverError::Effect(error)),
            Some(Ok(())) => Ok(runtime::Progress::Complete(runtime::Evidence {
                scope,
                value: runtime::PreparedService {
                    storage_ready: true,
                    receive_state_restored: true,
                },
            })),
        }
    }

    fn start_registration(
        &mut self,
        network: &NetworkContext,
        index: usize,
        owner: runtime::OwnerToken,
    ) -> Result<(), GroupDriverError> {
        let entry = &self.owners[index];
        let key = entry
            .key
            .as_ref()
            .ok_or(GroupDriverError::MissingOwner)?
            .clone();
        let secret = || IdentitySecretKey::new(*key.material().as_bytes());
        let sync = staged_service_registration(
            transport::destination_config(self.options.carrier.sync)
                .map_err(NetworkAttachError::Transport)?,
            secret(),
        )
        .map_err(GroupDriverError::Registration)?;
        let enrollment_config =
            transport::enrollment::destination_config(self.options.carrier.enrollment)
                .map_err(NetworkAttachError::Transport)?;
        #[cfg(feature = "contact-card")]
        let enrollment_config = {
            let mut config = enrollment_config;
            config.announce_app_data = contact::card(entry)?;
            config
        };
        let enrollment = staged_service_registration(enrollment_config, secret())
            .map_err(GroupDriverError::Registration)?;
        let endpoints = {
            let host = network
                .host()
                .service_client()
                .map_err(NetworkAttachError::Host)?;
            [
                host.protocols().service_endpoint(),
                host.protocols().service_endpoint(),
            ]
        };
        let prepared =
            network.prepare(entry.dispatch.clone(), key.clone(), self.options.carrier)?;
        let expected = [
            prepared.registration.sync_destination(),
            prepared.registration.enrollment_destination(),
        ];
        let task_endpoints = endpoints.clone();
        let entry = &mut self.owners[index];
        #[cfg(feature = "contact-card")]
        {
            entry.contact.installed = entry.contact.name;
        }
        entry.route = Some(prepared.registration);
        entry.queues = Some((prepared.sync_jobs, prepared.enrollment_jobs));
        entry.endpoints = Some(endpoints);
        entry.registration = Some(Task::spawn(
            network,
            owner,
            Effect::Registration,
            async move {
                let _key = key;
                for ((endpoint, registration), destination) in task_endpoints
                    .into_iter()
                    .zip([sync, enrollment])
                    .zip(expected)
                {
                    let registered = endpoint
                        .register(registration)
                        .await
                        .map_err(EffectFailure::Service)?;
                    if registered.as_bytes() != destination.as_bytes() {
                        return Err(EffectFailure::WrongDestination);
                    }
                }
                Ok(())
            },
        ));
        Ok(())
    }

    fn activate_service_inner(
        &mut self,
        scope: runtime::Scope,
        plan: runtime::ServicePlan,
    ) -> Result<runtime::Progress<runtime::Evidence<()>>, GroupDriverError> {
        if plan.service != GROUP_SERVICE {
            return Err(LocalGroupsError::UnsupportedService(plan.service).into());
        }
        let context = self.network()?.clone();
        let index = self.index(scope.owner)?;
        if self.owners[index].runner.is_none() {
            self.start_runner(&context, index, scope.owner)?;
        }
        if let Some(Err(error)) = self.owners[index]
            .runner
            .as_mut()
            .ok_or(GroupDriverError::MissingOwner)?
            .poll(&self.wake)
        {
            return Err(GroupDriverError::Effect(error));
        }
        Ok(runtime::Progress::Complete(runtime::Evidence {
            scope,
            value: (),
        }))
    }

    fn start_runner(
        &mut self,
        context: &NetworkContext,
        index: usize,
        owner: runtime::OwnerToken,
    ) -> Result<(), GroupDriverError> {
        let entry = &mut self.owners[index];
        let (sync_jobs, enrollment_jobs) =
            entry.queues.take().ok_or(GroupDriverError::MissingOwner)?;
        let route = entry.route.as_ref().ok_or(GroupDriverError::MissingOwner)?;
        let runner = Runner {
            scope: route.scope().clone(),
            dispatch: entry.dispatch.clone(),
            ingress_ready: entry.ingress_ready.clone(),
            owner_wake: self.wake.clone(),
            sync_destination: route.sync_destination(),
            enrollment_destination: route.enrollment_destination(),
            endpoints: entry
                .endpoints
                .as_ref()
                .ok_or(GroupDriverError::MissingOwner)?
                .clone(),
            key: entry
                .key
                .as_ref()
                .ok_or(GroupDriverError::MissingOwner)?
                .clone(),
            identity: entry.identity.ok_or(GroupDriverError::MissingOwner)?,
            submission: self.submission.clone(),
            options: self.options,
            sync_jobs,
            enrollment_jobs,
        };
        // The shared durable schedule owns every unsolicited announce.
        let (_, requests) = groups::announce_control(None)
            .map_err(|error| GroupDriverError::Effect(Arc::new(EffectFailure::Group(error))))?;
        let (start, ready) = oneshot::channel();
        let (stop, stopping) = watch::channel(false);
        entry.start = Some(start);
        entry.stop = Some(stop);
        entry.runner = Some(Task::spawn(
            context,
            owner,
            Effect::Runner,
            runner.run(ready, stopping, requests),
        ));
        Ok(())
    }

    fn fence_previous_workers_inner(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<runtime::Progress<runtime::Evidence<bool>>, GroupDriverError> {
        let identity = Self::reference(scope);
        if self.owners.iter().any(|entry| {
            entry.owner != scope.owner && entry.identity == Some(identity) && !entry.quiesced
        }) {
            return Err(GroupDriverError::WrongOwner);
        }
        Ok(runtime::Progress::Complete(runtime::Evidence {
            scope,
            value: true,
        }))
    }

    fn quiesce_service_inner(
        &mut self,
        scope: runtime::Scope,
        plan: runtime::ServicePlan,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::QuiescedService>>, GroupDriverError>
    {
        if plan.service != GROUP_SERVICE {
            return Err(LocalGroupsError::UnsupportedService(plan.service).into());
        }
        if let Ok(index) = self.index(scope.owner) {
            if !self.cleanup(index)? {
                return Ok(runtime::Progress::Pending);
            }
        }
        Ok(self.local.quiesce(scope)?)
    }

    fn release_identity_inner(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<
        runtime::Progress<runtime::Evidence<runtime::ReleasedIdentity<SERVICES>>>,
        GroupDriverError,
    > {
        if let Ok(index) = self.index(scope.owner) {
            if self.owners[index].route.is_some() && !self.owners[index].quiesced {
                return Ok(runtime::Progress::Pending);
            }
        }
        let result = self.local.release_identity(scope)?;
        if matches!(result, runtime::Progress::Complete(_)) {
            if let Ok(index) = self.index(scope.owner) {
                drop(self.owners.swap_remove(index));
            }
        }
        Ok(result)
    }

    fn activation_plan_inner(
        &self,
        identity: &core::IdentityRecord<SERVICES>,
    ) -> Result<runtime::ActivationPlan<SERVICES>, GroupDriverError> {
        let mut services = [None; SERVICES];
        for (slot, service) in services.iter_mut().zip(identity.services.iter()) {
            if service != GROUP_SERVICE {
                return Err(LocalGroupsError::UnsupportedService(service).into());
            }
            *slot = Some(runtime::ServicePlan {
                service,
                resources: self.options.service_resources()?,
                requires_receive_state: true,
                capabilities: runtime::Capabilities::QUALIFIED,
            });
        }
        let plan = runtime::ActivationPlan {
            identity_resources: runtime::Resources {
                held_keys: 1,
                ..runtime::Resources::ZERO
            },
            services,
        };
        plan.total()?;
        Ok(plan)
    }

    fn dependencies_inner(
        &mut self,
        identity: core::IdentityReference,
        services: core::ServiceSet<SERVICES>,
    ) -> Result<core::DependencyReport<SERVICES>, GroupDriverError> {
        let mut report = self.local.dependencies(identity, services)?;
        if self.owners.iter().any(|entry| {
            entry.identity == Some(identity) && entry.failure.is_some() && !entry.quiesced
        }) {
            for entry in report.entries.iter_mut().flatten() {
                if entry.service == GROUP_SERVICE {
                    entry.recovery_pending = true;
                }
            }
        }
        Ok(report)
    }
}

/// Pause both endpoints and wait for their in-flight work, then finish the
/// pause. The host has no drain notification, so this checks with a backoff
/// and gives up at a deadline.
async fn retire(
    scope: HostServiceScope,
    endpoints: [ServiceEndpoint; 2],
    key: CatalogKeyLease,
) -> Result<(), EffectFailure> {
    let _key = key;
    scope.wait_drained().await;
    let links: Vec<_> = scope
        .outgoing_links()
        .map_err(EffectFailure::Scope)?
        .into_iter()
        .map(|link| prns_runtime::routing::links::LinkId::new(link.into_bytes()))
        .collect();
    for endpoint in endpoints {
        let pause = match endpoint.prepare_pause(links.clone()).await {
            Ok(pause) => pause,
            Err(ServiceLifecycleError::NotRegistered) => continue,
            Err(error) => return Err(EffectFailure::Service(error)),
        };
        // Group destinations use no ratchets; MLS receive state lives in the
        // group store.
        if pause.ratchets().is_some() {
            return Err(EffectFailure::UnexpectedReceiveState);
        }
        let mut wait = DRAIN_FIRST_WAIT;
        let deadline = tokio::time::Instant::now() + DRAIN_DEADLINE;
        while !pause.is_drained() {
            if tokio::time::Instant::now() >= deadline {
                return Err(EffectFailure::DrainTimedOut);
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(DRAIN_MAX_WAIT);
        }
        endpoint
            .finish_pause(&pause)
            .await
            .map_err(EffectFailure::Service)?;
    }
    Ok(())
}

/// Everything one runner task owns.
struct Runner {
    scope: HostServiceScope,
    dispatch: DispatchLease,
    ingress_ready: Arc<AtomicBool>,
    owner_wake: Waker,
    sync_destination: prns_host::DestinationHash,
    enrollment_destination: prns_host::DestinationHash,
    endpoints: [ServiceEndpoint; 2],
    key: CatalogKeyLease,
    identity: core::IdentityReference,
    submission: Submission,
    options: DriverOptions,
    sync_jobs: mpsc::Receiver<transport::RequestJob>,
    enrollment_jobs: mpsc::Receiver<transport::enrollment::RequestJob>,
}
impl Runner {
    async fn run(
        self,
        ready: oneshot::Receiver<runtime::NetworkPermit>,
        stopping: watch::Receiver<bool>,
        requests: groups::AnnounceRequests,
    ) -> Result<(), EffectFailure> {
        let scope = self.scope.clone();
        let result = self.serve(ready, stopping, requests).await;
        if result.is_err() {
            scope.fence();
        }
        result
    }

    async fn serve(
        self,
        ready: oneshot::Receiver<runtime::NetworkPermit>,
        mut stopping: watch::Receiver<bool>,
        requests: groups::AnnounceRequests,
    ) -> Result<(), EffectFailure> {
        let Self {
            scope,
            dispatch,
            ingress_ready,
            owner_wake,
            sync_destination,
            enrollment_destination,
            endpoints,
            key,
            identity,
            submission,
            options,
            sync_jobs,
            enrollment_jobs,
        } = self;
        let _key = key;
        let permit = tokio::select! {
            value = ready => match value {
                Ok(permit) => permit,
                Err(_) => return Ok(()),
            },
            _ = stopping.wait_for(|value| *value) => return Ok(()),
        };
        if *stopping.borrow() || scope.check_open().is_err() {
            return Ok(());
        }
        let client =
            local::client::runner_client(submission.clone(), identity, permit, dispatch.clone())
                .map_err(EffectFailure::Group)?;
        let _observations = submission
            .observe_runner(identity, permit.owner(), &client)
            .map_err(EffectFailure::Group)?;
        for endpoint in endpoints {
            let activation = scope
                .protocol_operation(move |_| async move { endpoint.activate_ingress().await })
                .await;
            match activation {
                // A stop or close can fence the scope after confirmation but
                // before this queued activation. Other failures are kept.
                Err(HostServiceScopeError::Fenced) if !dispatch.is_open() => return Ok(()),
                result => result
                    .map_err(EffectFailure::Scope)?
                    .map_err(EffectFailure::Service)?,
            }
        }
        ingress_ready.store(true, Ordering::Release);
        owner_wake.wake_by_ref();
        let result = groups::run_hub(
            groups::HubConfig {
                client,
                host: groups::HubHost::Scoped(scope),
                sync: groups::HubDestination {
                    destination: sync_destination,
                    jobs: sync_jobs,
                },
                enrollment: groups::HubDestination {
                    destination: enrollment_destination,
                    jobs: enrollment_jobs,
                },
                limits: options.carrier.sync,
                enrollment_limits: options.carrier.enrollment,
                policy: options.policy,
                announcements: groups::HubAnnouncements::Controlled(requests),
            },
            stopping,
        )
        .await;
        match result {
            // The transport checks the same scope; a close can fence it between
            // profile binding and the next constructor.
            Err(groups::Error::Transport(transport::Error::Network(
                transport::NetworkError::Scope(HostServiceScopeError::Fenced),
            ))) if !dispatch.is_open() => Ok(()),
            result => result.map_err(EffectFailure::Group),
        }
    }
}

impl owned::Driver<SERVICES> for GroupDriver {
    fn poll_recovery(
        &mut self,
        context: &mut TaskContext<'_>,
        admission: &mut dyn owned::RecoveryAdmission,
    ) {
        self.local.poll_recovery(context, admission);
    }

    fn poll_observations(&mut self, context: &mut TaskContext<'_>) {
        self.local.poll_observations(context);
        #[cfg(feature = "contact-card")]
        self.poll_contact_publications();
        self.poll_announcements(context);
        for entry in &mut self.owners {
            if entry.opened && !entry.dispatch.is_open() {
                entry.fence();
            }
            for task in [&mut entry.registration, &mut entry.runner]
                .into_iter()
                .flatten()
            {
                if let Some(Err(error)) = task.poll(context.waker()) {
                    entry.failure = Some(error);
                    if let Some(route) = &entry.route {
                        route.scope().fence();
                    }
                }
            }
        }
    }

    fn bind_dispatch(&mut self, owner: runtime::OwnerToken, dispatch: DispatchLease) {
        if owner != dispatch.owner() || self.owners.iter().any(|entry| entry.owner == owner) {
            return;
        }
        if self.owners.len() < MAX_IDENTITIES {
            self.owners.push(Resources::new(dispatch));
        }
    }

    #[cfg(feature = "contact-card")]
    fn validate_metadata(&self, metadata: core::Metadata) -> Result<(), core::Fault> {
        match metadata.published_name() {
            Some(name) => prns_identities::contact_card::validate_name(name)
                .map_err(|_| core::Fault::InvalidMetadata),
            None => Ok(()),
        }
    }

    #[cfg(feature = "contact-card")]
    fn bind_metadata(
        &mut self,
        owner: runtime::OwnerToken,
        identity: core::IdentityReference,
        metadata: core::Metadata,
    ) {
        if let Some(entry) = self.owners.iter_mut().find(|entry| entry.owner == owner) {
            if entry.identity.is_some_and(|current| current != identity) {
                entry.fence();
                return;
            }
            entry.identity = Some(identity);
            let name = contact::CardName::of(&metadata);
            if entry.contact.name != Some(name) {
                if let Some(publication) = &entry.contact.task {
                    publication.supersede();
                }
                entry.contact.name = Some(name);
                self.wake.wake_by_ref();
            }
        }
    }

    fn bind_key(&mut self, owner: runtime::OwnerToken, key: CatalogKeyLease) {
        if let Some(entry) = self.owners.iter_mut().find(|entry| entry.owner == owner) {
            entry.key = Some(key);
        }
    }

    fn dispatch_opened(&mut self, permit: runtime::NetworkPermit) {
        if permit.service() != GROUP_SERVICE {
            return;
        }
        let Some(entry) = self
            .owners
            .iter_mut()
            .find(|entry| entry.owner == permit.owner())
        else {
            return;
        };
        if entry.identity != Some(local::reference(permit.admission().identity)) {
            entry.fence();
            return;
        }
        if let Some(start) = entry.start.take() {
            entry.opened = true;
            if start.send(permit).is_err() {
                entry.fence();
            }
        }
    }

    fn activation_plan(
        &self,
        identity: &core::IdentityRecord<SERVICES>,
    ) -> Result<runtime::ActivationPlan<SERVICES>, GroupServiceError> {
        Ok(self.activation_plan_inner(identity)?)
    }

    fn dependencies(
        &mut self,
        identity: core::IdentityReference,
        services: core::ServiceSet<SERVICES>,
    ) -> Result<core::DependencyReport<SERVICES>, GroupServiceError> {
        Ok(self.dependencies_inner(identity, services)?)
    }

    fn classify_failure(&self, error: &GroupServiceError) -> core::ServiceFailure {
        error.service_failure()
    }
}

impl runtime::configuration::ServiceInitializer for GroupDriver {
    type Error = GroupServiceError;
    fn initialize_service(
        &mut self,
        ticket: core::EffectTicket,
        identity: core::IdentityGuard,
        _: core::KeyReference,
        service: core::ServiceId,
    ) -> Result<core::InitializedService, GroupServiceError> {
        Ok(self.local.initialize_service(ticket, identity, service)?)
    }
}

impl runtime::ScopedDriver<SERVICES> for GroupDriver {
    type Error = GroupServiceError;
    fn preflight(
        &mut self,
        scope: runtime::Scope,
        plan: &runtime::ActivationPlan<SERVICES>,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::Resources>>, GroupServiceError> {
        Ok(self.preflight_inner(scope, plan)?)
    }

    fn prepare_service(
        &mut self,
        scope: runtime::Scope,
        _: core::KeyReference,
        plan: runtime::ServicePlan,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::PreparedService>>, GroupServiceError>
    {
        Ok(self.prepare_service_inner(scope, plan)?)
    }

    fn activate_service(
        &mut self,
        scope: runtime::Scope,
        plan: runtime::ServicePlan,
    ) -> Result<runtime::Progress<runtime::Evidence<()>>, GroupServiceError> {
        Ok(self.activate_service_inner(scope, plan)?)
    }

    fn fence_previous_workers(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<runtime::Progress<runtime::Evidence<bool>>, GroupServiceError> {
        Ok(self.fence_previous_workers_inner(scope)?)
    }

    fn quiesce_service(
        &mut self,
        scope: runtime::Scope,
        plan: runtime::ServicePlan,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::QuiescedService>>, GroupServiceError>
    {
        Ok(self.quiesce_service_inner(scope, plan)?)
    }

    fn release_identity(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<
        runtime::Progress<runtime::Evidence<runtime::ReleasedIdentity<SERVICES>>>,
        GroupServiceError,
    > {
        Ok(self.release_identity_inner(scope)?)
    }
}

impl owned::CommandHandler<SERVICES, ServiceCommand> for GroupDriver {
    fn command(&mut self, job: ServiceCommand, admission: &mut dyn owned::Admission) {
        match job {
            ServiceCommand::Group(job) => self.local.command(job, admission),
            ServiceCommand::Announce(job) => self.announce_command(job, admission),
            ServiceCommand::Attach(context, reply) => {
                let _ = reply.send(self.attach(context));
            }
            ServiceCommand::Detach(reply) => {
                let _ = reply.send(self.detach());
            }
            #[cfg(all(test, unix))]
            ServiceCommand::Inspect(check) => check(self),
        }
    }

    fn reject(job: ServiceCommand) {
        match job {
            ServiceCommand::Group(job) => job.reject(),
            ServiceCommand::Announce(job) => job.fail(core::ApiError::Closing),
            ServiceCommand::Attach(_, reply) | ServiceCommand::Detach(reply) => {
                let _ = reply.send(Err(GroupDriverError::WorkerClosing));
            }
            #[cfg(all(test, unix))]
            ServiceCommand::Inspect(check) => drop(check),
        }
    }
}
