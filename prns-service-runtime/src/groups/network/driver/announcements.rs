//! Announces of the group destinations, scheduled for all identities by one
//! durable announce schedule.
use super::*;
use prns_host_runtime::owner::HostClient;
use prns_identities::announces::{
    AnnounceKey, AnnounceReply, AnnounceRequest, Configuration, FileAnnounceScheduler,
    InterfaceAvailability, Interval, Jitter, MonotonicMillis, Reservation, Settings, WallMillis,
};
use prns_identities_runtime::announce::Fault;
use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Mutex, PoisonError},
    task::Poll,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinHandle;

/// The schedule's file under the stores root.
const SCHEDULE_DIRECTORY: &str = "announces";
/// One bit per announced destination: sync, then enrollment.
const CHANNELS: u64 = 0b11;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// The shortest time between two interface checks.
const PROBE_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// The longest wait for an interface change before checking again anyway.
const PROBE_MAX_WAIT: Duration = Duration::from_secs(300);

/// The latest failure of the background announce work. It is cleared when an
/// announce goes out or a host is attached, and shown in the runtime status.
#[derive(Clone, Default)]
pub(crate) struct AnnouncementHealth(Arc<Mutex<Option<core::ApiError>>>);
impl AnnouncementHealth {
    pub(crate) fn latest(&self) -> Option<core::ApiError> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn record(&self, error: core::ApiError) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

pub(super) struct Announcements {
    pub(super) scheduler: FileAnnounceScheduler<MAX_IDENTITIES>,
    origin: Instant,
    alarm: Option<JoinHandle<()>>,
    probe: Option<JoinHandle<()>>,
    // When a probe last found an eligible interface. A result this recent is
    // reused, so a due announce that is not ready yet cannot start probes in
    // a loop.
    eligible_at: Option<Instant>,
    attempt: Option<Attempt>,
    health: AnnouncementHealth,
}

struct Attempt {
    owner: runtime::OwnerToken,
    reservation: Reservation,
    task: JoinHandle<u64>,
}

impl Announcements {
    pub(super) fn open(root: &Path, health: AnnouncementHealth) -> Result<Self, GroupDriverError> {
        let path = root.join(SCHEDULE_DIRECTORY);
        let exists = path.try_exists().map_err(|error| {
            GroupDriverError::Announce(announces::Error::Storage(prns_identities::Error::Io(error)))
        })?;
        let origin = Instant::now();
        let scheduler = if exists {
            FileAnnounceScheduler::open(path, MonotonicMillis::new(0), wall())
        } else {
            FileAnnounceScheduler::create_new(path, MonotonicMillis::new(0), wall())
        }
        .map_err(GroupDriverError::Announce)?;
        Ok(Self {
            scheduler,
            origin,
            alarm: None,
            probe: None,
            eligible_at: None,
            attempt: None,
            health,
        })
    }

    pub(super) fn now(&self) -> MonotonicMillis {
        MonotonicMillis::new(u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    pub(super) fn settings(&self, key: AnnounceKey, default: Interval) -> Settings {
        Settings {
            interval: self
                .scheduler
                .snapshot()
                .entries
                .iter()
                .flatten()
                .find(|entry| entry.key == key)
                .map_or(default, |entry| entry.configuration.interval),
        }
    }

    fn configure(
        &mut self,
        key: AnnounceKey,
        settings: Settings,
        enabled: bool,
    ) -> Result<(), core::ApiError> {
        settings.validate()?;
        let configuration = Configuration {
            channels: CHANNELS,
            interval: settings.interval,
            enabled,
        };
        let changed = self
            .scheduler
            .snapshot()
            .entries
            .iter()
            .flatten()
            .find(|entry| entry.key == key)
            .is_none_or(|entry| entry.configuration != configuration);
        let now = self.now();
        self.scheduler
            .configure(key, configuration, now, wall())
            .map_err(api_error)?;
        if changed {
            self.clear_alarm();
        }
        Ok(())
    }

    fn clear_alarm(&mut self) {
        if let Some(alarm) = self.alarm.take() {
            alarm.abort();
        }
    }

    fn wait(
        &mut self,
        network: &NetworkContext,
        duration: Duration,
        context: &mut TaskContext<'_>,
    ) {
        let mut alarm = network
            .executor()
            .spawn(async move { tokio::time::sleep(duration).await });
        if Pin::new(&mut alarm).poll(context).is_ready() {
            context.waker().wake_by_ref();
            return;
        }
        self.alarm = Some(alarm);
    }

    /// `Ready` once some interface can carry an announce. One probe task
    /// waits for interface changes; it never polls on a fixed period.
    fn poll_probe(&mut self, network: &NetworkContext, context: &mut TaskContext<'_>) -> Poll<()> {
        if self
            .eligible_at
            .is_some_and(|found| found.elapsed() < PROBE_MIN_INTERVAL)
        {
            return Poll::Ready(());
        }
        let probe = self.probe.get_or_insert_with(|| {
            network
                .executor()
                .spawn(wait_for_interface(network.host().clone()))
        });
        match Pin::new(probe).poll(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(_) => {
                self.probe = None;
                self.eligible_at = Some(Instant::now());
                Poll::Ready(())
            }
        }
    }

    pub(super) fn pending(&self, owner: runtime::OwnerToken) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| attempt.owner == owner)
    }

    pub(super) fn attached(&mut self) {
        self.health.clear();
    }

    /// Record a finished attempt. An announce that went out clears the latest
    /// failure.
    pub(super) fn complete(
        &mut self,
        reservation: Reservation,
        requested: u64,
    ) -> Result<(), core::ApiError> {
        self.scheduler
            .complete(reservation, requested, CHANNELS & !requested)
            .map_err(api_error)?;
        if requested != 0 {
            self.health.clear();
        }
        Ok(())
    }

    pub(super) fn detach(&mut self) {
        self.clear_alarm();
        if let Some(probe) = self.probe.take() {
            probe.abort();
        }
    }
}

impl Drop for Announcements {
    fn drop(&mut self) {
        // A normal close drains the attempt first. If unwinding skips that,
        // the reserved announce stays spent in the durable schedule.
        self.detach();
    }
}

/// Wait until the host has an interface that can carry an announce. Between
/// checks it waits for the interface store to change, with a growing timeout
/// for changes the store does not report, and checks at most once a second.
async fn wait_for_interface(host: HostClient) {
    let mut timeout = PROBE_MIN_INTERVAL;
    loop {
        let started = tokio::time::Instant::now();
        let probe = host
            .protocol_operation(|handle| async move {
                let changes = handle.interface_store().subscribe();
                (availability(&handle.interface_timing_inventory()), changes)
            })
            .await;
        match probe {
            Ok((InterfaceAvailability::Eligible, _)) => return,
            Ok((InterfaceAvailability::Unavailable, mut changes)) => {
                tokio::select! {
                    () = changes.changed() => {}
                    () = tokio::time::sleep(timeout) => {
                        timeout = (timeout * 2).min(PROBE_MAX_WAIT);
                    }
                }
            }
            // The host is stopping or busy. Detaching aborts this task.
            Err(_) => {
                tokio::time::sleep(timeout).await;
                timeout = (timeout * 2).min(PROBE_MAX_WAIT);
            }
        }
        tokio::time::sleep_until(started + PROBE_MIN_INTERVAL).await;
    }
}

fn wall() -> Option<WallMillis> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| u64::try_from(value.as_millis()).ok())
        .map(WallMillis::new)
}

pub(super) fn key(identity: core::IdentityReference) -> AnnounceKey {
    AnnounceKey {
        identity: identity.id,
        service: GROUP_SERVICE,
    }
}

fn api_error(error: announces::Error<prns_identities::Error>) -> core::ApiError {
    use prns_identities_core::{ApiError, RuntimeFailure, StorageFailure};
    match error {
        announces::Error::Storage(error) => ApiError::from(&error),
        announces::Error::Fault(Fault::InvalidConfiguration | Fault::InvalidOutcome) => {
            ApiError::InvalidInput
        }
        announces::Error::Fault(Fault::InvalidSnapshot) => ApiError::Storage {
            reason: StorageFailure::Corrupt,
        },
        announces::Error::Fault(Fault::Capacity) => ApiError::Runtime {
            reason: RuntimeFailure::Capacity,
        },
        announces::Error::Fault(Fault::UnknownKey) => ApiError::Runtime {
            reason: RuntimeFailure::UnknownIdentity,
        },
        announces::Error::Fault(Fault::Exhausted) => ApiError::Runtime {
            reason: RuntimeFailure::Exhausted,
        },
        announces::Error::Fault(Fault::ReloadRequired) => ApiError::Runtime {
            reason: RuntimeFailure::StorageNotReady,
        },
        announces::Error::Fault(Fault::StaleReservation) => ApiError::Runtime {
            reason: RuntimeFailure::StaleAuthority,
        },
    }
}

fn admission_error(error: owned::AdmissionError) -> core::ApiError {
    let error: owned::Error<std::convert::Infallible> = match error {
        owned::AdmissionError::Store(error) => owned::Error::Store(error),
        owned::AdmissionError::Authority(error) => owned::Error::Authority(error),
        owned::AdmissionError::Runtime(error) => owned::Error::Runtime(error),
    };
    error.api_error(|never| match *never {})
}

/// Whether the identity's announce data is current. Updating the contact card
/// only delays the announce; the manual request and the schedule are kept.
pub(super) fn payload_ready(entry: &Resources) -> bool {
    #[cfg(feature = "contact-card")]
    if !entry.contact.current() {
        return false;
    }
    online(entry)
}

pub(super) fn online(entry: &Resources) -> bool {
    entry.opened
        && entry.ingress_ready.load(Ordering::Acquire)
        && entry.dispatch.is_open()
        && !entry.quiesced
        && entry.failure.is_none()
        && entry
            .route
            .as_ref()
            .is_some_and(|route| route.scope().check_open().is_ok())
}

fn availability(
    interfaces: &[prns_runtime::node_introspection::InterfaceTimingSnapshot],
) -> InterfaceAvailability {
    use prns_core::interfaces::InterfaceKind;
    let eligible = interfaces.iter().any(|interface| {
        interface.connection.is_online()
            && interface.capabilities.allows_transmit()
            && interface
                .id
                .kind()
                .is_some_and(|kind| kind != InterfaceKind::Loopback && kind.member_kind().is_none())
    });
    if eligible {
        InterfaceAvailability::Eligible
    } else {
        InterfaceAvailability::Unavailable
    }
}

impl GroupDriver {
    pub(super) fn announce_command(
        &mut self,
        job: announces::AnnounceJob,
        admission: &mut dyn owned::Admission,
    ) {
        job.execute(|identity, request| {
            let access = match request {
                AnnounceRequest::Settings => owned::Access::History,
                AnnounceRequest::SetSettings(_) | AnnounceRequest::Manual => {
                    owned::Access::LocalMutation
                }
            };
            let permit = admission
                .acquire(identity, access)
                .map_err(admission_error)?;
            let result = self.announce_request(identity, request);
            admission
                .settle(permit, runtime::Settlement::Committed)
                .map_err(admission_error)?;
            result
        });
    }

    pub(super) fn announce_request(
        &mut self,
        identity: core::IdentityReference,
        request: AnnounceRequest,
    ) -> Result<AnnounceReply, core::ApiError> {
        let key = key(identity);
        let enabled = self
            .owners
            .iter()
            .any(|entry| entry.identity == Some(identity) && online(entry));
        let settings = self
            .announcements
            .settings(key, self.options.announce_interval);
        match request {
            AnnounceRequest::Settings => Ok(AnnounceReply::Settings(settings)),
            AnnounceRequest::SetSettings(settings) => {
                self.announcements.configure(key, settings, enabled)?;
                self.wake.wake_by_ref();
                Ok(AnnounceReply::Settings(settings))
            }
            AnnounceRequest::Manual => {
                self.announcements.configure(key, settings, enabled)?;
                let now = self.announcements.now();
                let result = self
                    .announcements
                    .scheduler
                    .request_manual(key, now, wall())
                    .map_err(api_error)?;
                self.announcements.clear_alarm();
                self.wake.wake_by_ref();
                Ok(AnnounceReply::Manual(result))
            }
        }
    }

    pub(super) fn poll_announcements(&mut self, context: &mut TaskContext<'_>) {
        if let Err(error) = self.poll_announcements_inner(context) {
            self.announcements.health.record(error);
        }
    }

    pub(super) fn poll_announcements_inner(
        &mut self,
        context: &mut TaskContext<'_>,
    ) -> Result<(), core::ApiError> {
        // A finished attempt is recorded before anything new is reserved, even
        // if its client is gone, the identity paused or the runtime is closing.
        if let Some(attempt) = &mut self.announcements.attempt {
            let Poll::Ready(result) = Pin::new(&mut attempt.task).poll(context) else {
                return Ok(());
            };
            let requested = result.unwrap_or(0);
            let reservation = attempt.reservation;
            self.announcements.attempt = None;
            self.announcements.complete(reservation, requested)?;
        }
        // The dispatch lease closes together with identity admission. Disable
        // entries of paused identities before looking at new work; saved
        // settings and spent budget are kept.
        let entries = self.announcements.scheduler.snapshot().entries;
        for entry in entries.into_iter().flatten() {
            let enabled = self.owners.iter().any(|owner| {
                owner
                    .identity
                    .is_some_and(|identity| key(identity) == entry.key)
                    && online(owner)
            });
            self.announcements.configure(
                entry.key,
                Settings {
                    interval: entry.configuration.interval,
                },
                enabled,
            )?;
        }
        let online_identities: Vec<_> = self
            .owners
            .iter()
            .filter(|entry| online(entry))
            .filter_map(|entry| entry.identity)
            .collect();
        for identity in online_identities {
            let key = key(identity);
            let settings = self
                .announcements
                .settings(key, self.options.announce_interval);
            self.announcements.configure(key, settings, true)?;
        }
        let Some(network) = self.network.clone() else {
            return Ok(());
        };
        if !self.owners.iter().any(online) {
            return Ok(());
        }
        let now = self.announcements.now();
        let Some(deadline) = self
            .announcements
            .scheduler
            .next_ready_at(now)
            .map_err(api_error)?
        else {
            self.announcements.detach();
            return Ok(());
        };
        if let Some(alarm) = &mut self.announcements.alarm {
            if Pin::new(alarm).poll(context).is_pending() {
                return Ok(());
            }
            self.announcements.alarm = None;
        }
        if deadline > now {
            let wait = Duration::from_millis(deadline.as_u64() - now.as_u64());
            self.announcements.wait(&network, wait, context);
            return Ok(());
        }
        if self
            .announcements
            .poll_probe(&network, context)
            .is_pending()
        {
            return Ok(());
        }
        let mut entropy = [0; 2];
        getrandom::fill(&mut entropy).map_err(|_| core::ApiError::Storage {
            reason: core::StorageFailure::Entropy,
        })?;
        let owners = &self.owners;
        let now = self.announcements.now();
        let reservation = self
            .announcements
            .scheduler
            .reserve_next_matching(
                now,
                wall(),
                InterfaceAvailability::Eligible,
                Jitter::new(u16::from_le_bytes(entropy)),
                |key| {
                    owners.iter().any(|entry| {
                        payload_ready(entry)
                            && entry
                                .identity
                                .is_some_and(|identity| identity.id == key.identity)
                    })
                },
            )
            .map_err(api_error)?;
        let Some(reservation) = reservation else {
            return Ok(());
        };
        let entry = self
            .owners
            .iter()
            .find(|entry| {
                payload_ready(entry)
                    && entry
                        .identity
                        .is_some_and(|identity| identity.id == reservation.key().identity)
            })
            .ok_or(core::ApiError::WorkerStopped)?;
        let route = entry.route.as_ref().ok_or(core::ApiError::WorkerStopped)?;
        let scope = route.scope().clone();
        let destinations = [route.sync_destination(), route.enrollment_destination()];
        let task = network.executor().spawn(async move {
            let mut requested = 0;
            for (index, destination) in destinations.into_iter().enumerate() {
                let result = tokio::time::timeout(
                    ATTEMPT_TIMEOUT,
                    scope.execute(prns_host::HostCommand::Announce {
                        destination,
                        interface: None,
                    }),
                )
                .await;
                if matches!(result, Ok(Ok(Ok(prns_host::CommandOutcome::Announced)))) {
                    requested |= 1 << index;
                }
            }
            requested
        });
        self.announcements.attempt = Some(Attempt {
            owner: entry.owner,
            reservation,
            task,
        });
        context.waker().wake_by_ref();
        Ok(())
    }
}
