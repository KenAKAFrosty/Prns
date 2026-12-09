//! Caller-owned routing and bounded polling for several groups on one host.

mod inbound;
mod outbound;
use crate::diagnostics::{self, Event};
use crate::runner::{exchange, retry_busy, Stored, SyncClient};
use crate::{Client, Clock, Error, NetworkConfig, SystemClock};
use futures_util::{stream::FuturesUnordered, StreamExt};
use inbound::{inbound_enrollment, inbound_sync};
use outbound::outbound;
use prns_groups_core::sync::{
    PathCapabilities, PeerSchedule, SyncActivity, SyncIssue, SyncPhase, SyncPolicy, SyncWake,
};
use prns_groups_reticulum::{
    enrollment, request_effect, request_group, serve_storage_with_options, Limits, LinkPool,
    Network, RequestEffect, RequestJob, SyncBudget, SyncOptions,
};
use prns_groups_service::{ControlReference, Endpoint, EnvelopeInfo, GroupId};
use prns_host::DestinationHash;
use prns_host_runtime::owner::HostClient;
use prns_host_runtime::service_scope::HostServiceScope;
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::Instant;

/// What every hub lane shares: the store, the host and the fixed
/// destinations, limits and policy.
#[derive(Clone)]
struct Lanes {
    client: Client,
    host: Carrier,
    sync_destination: DestinationHash,
    enrollment_destination: DestinationHash,
    limits: Limits,
    enrollment_limits: enrollment::Limits,
    policy: SyncPolicy,
}

#[derive(Clone)]
struct Carrier {
    host: HostClient,
    scope: Option<HostServiceScope>,
    links: LinkPool,
}
impl Carrier {
    fn new(host: HostClient, scope: Option<HostServiceScope>) -> Self {
        Self {
            host,
            scope,
            links: LinkPool::new(RETAINED_LINKS),
        }
    }
    fn identity(&self) -> Result<prns_host::IdentityHash, Error> {
        match &self.scope {
            Some(scope) => Ok(scope.identity_hash()),
            None => self.host.identity_hash().map_err(|_| Error::Unavailable),
        }
    }
    fn sync(
        &self,
        destination: DestinationHash,
        peers: Vec<prns_groups_reticulum::Peer>,
        limits: Limits,
    ) -> Result<Network, prns_groups_reticulum::NetworkError> {
        match &self.scope {
            Some(scope) => Network::scoped(scope.clone(), destination, peers, limits),
            None => Network::new(self.host.clone(), destination, peers, limits),
        }
        .map(|network| network.with_link_pool(self.links.clone()))
    }
    fn enrollment(
        &self,
        destination: DestinationHash,
        limits: enrollment::Limits,
    ) -> Result<enrollment::Network, prns_groups_reticulum::NetworkError> {
        match &self.scope {
            Some(scope) => enrollment::Network::scoped(scope.clone(), destination, limits),
            None => enrollment::Network::new(self.host.clone(), destination, limits),
        }
    }
}

const POLL: Duration = Duration::from_secs(2);
/// Idle sync Links kept between rounds, one per remote identity across all
/// groups. Each holds an outgoing Link slot of the identity's host scope (the
/// chat application grants eight) until Reticulum reports it closed, beside up
/// to `MAX_IN_FLIGHT` attempts and an enrollment exchange. Four leaves that
/// headroom; peers beyond the first four to hold a slot open a Link per round.
const RETAINED_LINKS: usize = 4;
const STORE_WAIT: Duration = Duration::from_secs(10);
const MAX_IN_FLIGHT: usize = 2;
/// A sweep pages the catalog and enrollment work. It runs after a local or
/// enrollment commit, after an attempt or an inbound Submit stored envelopes,
/// and when enrollment work is due. This bounds how long a change that raises
/// none of those (a maintenance expiry) waits to be seen; between sweeps only
/// due or hinted pairs touch storage.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// A change a running sweep's cursors may already have passed. It is cleared
/// only when a sweep starts from the first group and work row, so another
/// full sweep follows the one it interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rescan {
    Nothing,
    /// Stored envelopes can complete a delivery that enrollment work, such as
    /// a join waiting for a receipt, depends on. The sweep follows one poll
    /// after the last.
    Delivery,
    /// A commit can queue work behind either cursor. The sweep follows at
    /// once, unless the last one failed a read.
    Commit,
}
const BUDGET: SyncBudget = SyncBudget {
    max_requests: 8,
    max_envelopes: 4,
    max_bytes: 262_144,
};

/// The host a hub runs on.
pub enum HubHost {
    /// The caller's existing host.
    Shared(HostClient),
    /// One immutable identity generation on a shared host. Stop and join the
    /// hub, fence and drain the scope and storage lane, then complete the
    /// endpoint teardown barrier before acknowledging lifecycle quiescence.
    Scoped(HostServiceScope),
}

/// How the hub announces its destinations.
pub enum HubAnnouncements {
    /// At the policy's announce interval, with no caller control.
    Policy,
    /// Live announcement configuration and a bounded manual request lane. The
    /// caller owns the matching `AnnounceControl`.
    Controlled(crate::AnnounceRequests),
}

/// A destination the hub serves and the request jobs dispatched to it.
pub struct HubDestination<J> {
    pub destination: DestinationHash,
    pub jobs: mpsc::Receiver<J>,
}

/// Everything one multi-group hub needs.
pub struct HubConfig {
    pub client: Client,
    pub host: HubHost,
    pub sync: HubDestination<RequestJob>,
    pub enrollment: HubDestination<enrollment::RequestJob>,
    pub limits: Limits,
    pub enrollment_limits: enrollment::Limits,
    /// Bounded link and scheduling policy. At most two outbound attempts
    /// progress concurrently; an unavailable peer cannot monopolize the sole
    /// outbound lane.
    pub policy: SyncPolicy,
    pub announcements: HubAnnouncements,
}

/// Multiplex identified enrollment and per-group synchronization on the
/// caller's host. Configuration is reloaded for every sync attempt and fenced
/// by control head on the storage lane. Stop drops owned Link waiters, but
/// never cancels a database mutation already admitted by `Client`.
pub async fn run(config: HubConfig, mut stop: watch::Receiver<bool>) -> Result<(), Error> {
    let HubConfig {
        client,
        host,
        sync:
            HubDestination {
                destination: sync_destination,
                jobs: sync_jobs,
            },
        enrollment:
            HubDestination {
                destination: enrollment_destination,
                jobs: enrollment_jobs,
            },
        limits,
        enrollment_limits,
        policy,
        announcements,
    } = config;
    let host = match host {
        HubHost::Shared(host) => Carrier::new(host, None),
        HubHost::Scoped(scope) => Carrier::new(scope.host().clone(), Some(scope)),
    };
    if !policy.is_valid() {
        return Err(Error::Configuration);
    }
    let (_control, announcements) = match announcements {
        HubAnnouncements::Policy => {
            let (control, requests) =
                crate::announce_control(Some(policy.announce_interval_millis))?;
            (Some(control), requests)
        }
        HubAnnouncements::Controlled(requests) => (None, requests),
    };
    if *stop.borrow() {
        return Ok(());
    }
    let support = crate::ProfileSupport::new(
        limits.max_envelope_bytes().map_err(carrier_error)?,
        enrollment_limits
            .max_application_frame_bytes()
            .map_err(carrier_error)?,
    )
    .map_err(|_| Error::Configuration)?;
    // Install on the actual owner lane before exposing runner readiness. The
    // same bound governs later Create/Offer/Join jobs, including other clients
    // and lexical views. A failed or cancelled waiter cannot undo installation.
    tokio::select! {
        result = retry_busy(POLL, || client.bind_profile_support(support)) => result?,
        _ = stop.wait_for(|value| *value) => return Ok(()),
    }
    let enrollment = host
        .enrollment(enrollment_destination, enrollment_limits)
        .and_then(|network| network.with_sync_policy(policy))
        .map_err(carrier_error)?;
    // This also validates sync limits and the destination when there are no
    // groups yet. Peer membership is loaded only for a concrete group attempt.
    host.sync(sync_destination, Vec::new(), limits)
        .map_err(carrier_error)?;
    let stored_identity = tokio::select! {
        result = tokio::time::timeout(STORE_WAIT, retry_busy(POLL, || async {
            client.identity().await.map_err(|error| match error {
                crate::ApiError::Busy => Error::Busy,
                error => Error::Api(error),
            })
        })) => result.map_err(|_| Error::Unavailable)??,
        _ = stop.wait_for(|value| *value) => return Ok(()),
    };
    if stored_identity != host.identity()? {
        return Err(Error::Configuration);
    }
    let _progress_lease = client.progress.start()?;
    let inbound_enrollment = inbound_enrollment(&client, &enrollment, enrollment_jobs);
    let recoveries = crate::schedule::Recoveries::default();
    let inbound_stored = Notify::new();
    let lanes = Lanes {
        client: client.clone(),
        host: host.clone(),
        sync_destination,
        enrollment_destination,
        limits,
        enrollment_limits,
        policy,
    };
    let inbound_sync = inbound_sync(&lanes, sync_jobs, &recoveries, &inbound_stored);
    let outbound = outbound(&lanes, &recoveries, &inbound_stored);
    let announces = crate::announces::run(
        &host.host,
        host.scope.as_ref(),
        [sync_destination, enrollment_destination],
        announcements,
    );
    tokio::pin!(inbound_enrollment, inbound_sync, outbound, announces);
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        tokio::select! {
            result = &mut inbound_enrollment => return result,
            result = &mut inbound_sync => return result,
            result = &mut outbound => return result,
            result = &mut announces => return result,
            changed = stop.changed() => if changed.is_err() { return Ok(()); },
        }
    }
}

fn carrier_error(error: prns_groups_reticulum::NetworkError) -> Error {
    Error::Transport(error.into())
}

fn now_seconds() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| Error::Clock)
}

fn storage(client: &Client, config: NetworkConfig) -> SyncClient {
    SyncClient {
        client: client.for_group(config.group).at_control(config.control),
        config,
    }
}

async fn network(
    host: &Carrier,
    destination: DestinationHash,
    limits: Limits,
    policy: SyncPolicy,
    config: &NetworkConfig,
) -> Result<Network, Error> {
    if host.identity()? != config.local_reticulum_identity {
        return Err(Error::Configuration);
    }
    let network = host
        .sync(destination, config.peers.clone(), limits)
        .and_then(|network| network.with_sync_policy(policy))
        .map_err(carrier_error)?;
    network.authorize_peers().await.map_err(carrier_error)?;
    Ok(network)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SyncKey {
    group: GroupId,
    peer: Endpoint,
    identity: prns_host::IdentityHash,
    control: ControlReference,
    incarnation: prns_groups_store::StoreIncarnation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WorkKey {
    Enrollment(crate::enrollment::WorkId, [u8; 32], prns_host::IdentityHash),
    Sync(SyncKey),
}

impl WorkKey {
    fn identity(&self) -> prns_host::IdentityHash {
        match self {
            Self::Enrollment(_, _, identity) => *identity,
            Self::Sync(key) => key.identity,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Page the catalog and enrollment work from the saved cursors.
    Sweep,
    /// Load one group that has a due pair or an inbound hint.
    Visit(GroupId),
}

fn enrollment_key(item: &crate::enrollment::Work) -> WorkKey {
    WorkKey::Enrollment(
        item.id,
        <[u8; 32]>::from(Sha256::digest(&item.frame)),
        item.recipient,
    )
}

fn peer_active(active: &[WorkKey], key: &WorkKey) -> bool {
    active
        .iter()
        .any(|entry| entry.identity() == key.identity())
}

struct Schedule<K> {
    key: K,
    due: Instant,
    not_before: Instant,
    failed: bool,
    recovered: bool,
    state: PeerSchedule,
    push: crate::delivery::PushState,
    outbox: crate::OutboxObservation,
    issue: Option<SyncIssue>,
    /// Outbox generation of this pair's last pending-work probe.
    probed: Option<u64>,
    /// Last sweep cycle that observed this pair or work item.
    seen: u64,
}

impl<K> Schedule<K> {
    /// When this pair next needs storage: its due time or, after a local commit
    /// since its last probe, as soon as its spacing lets that commit's work
    /// start it. Back-off is decided here, before any storage read.
    fn wake_at(&self, outbox: u64) -> Instant {
        if self.probed == Some(outbox) {
            self.due
        } else {
            self.due.min(self.not_before)
        }
    }
}

/// Disposable scheduling metadata for live pairs and enrollment work; never
/// payloads, keys or receipts. Entries leave only when their pair or work item
/// is gone, never to make room, so a back-off is never silently reset.
struct Backoffs<K> {
    entries: Vec<Schedule<K>>,
    progress: Option<(Arc<crate::progress::ProgressTracker>, u64)>,
    /// Advanced by every local commit; a pair probes its outbox again only
    /// when due, recovered or behind this generation.
    outbox: u64,
    rescan: Rescan,
    cycle: u64,
}
impl<K: PartialEq> Backoffs<K> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            progress: None,
            outbox: 0,
            rescan: Rescan::Nothing,
            cycle: 0,
        }
    }
    fn due(&self, key: &K, now: Instant) -> bool {
        self.entries
            .iter()
            .find(|entry| &entry.key == key)
            .is_none_or(|entry| entry.due <= now)
    }
    /// Whether this pair must read its outbox now: when due, after an inbound
    /// hint, or after a local commit once its spacing has elapsed.
    fn needs_probe(&self, key: &K, now: Instant) -> bool {
        self.entries
            .iter()
            .find(|entry| &entry.key == key)
            .is_none_or(|entry| entry.recovered || entry.wake_at(self.outbox) <= now)
    }
    fn probed(&mut self, key: K, now: Instant) {
        let outbox = self.outbox;
        self.entry(key, now).probed = Some(outbox);
    }
    fn entry(&mut self, key: K, now: Instant) -> &mut Schedule<K> {
        let index = match self.entries.iter().position(|entry| entry.key == key) {
            Some(index) => index,
            None => {
                self.entries.push(Schedule {
                    key,
                    due: now,
                    not_before: now,
                    failed: false,
                    recovered: false,
                    state: PeerSchedule::default(),
                    push: crate::delivery::PushState::default(),
                    outbox: crate::OutboxObservation::Unknown,
                    issue: None,
                    probed: None,
                    seen: self.cycle,
                });
                self.entries.len() - 1
            }
        };
        &mut self.entries[index]
    }
    fn push_state(&self, key: &K) -> crate::delivery::PushState {
        self.entries
            .iter()
            .find(|entry| &entry.key == key)
            .map(|entry| entry.push)
            .unwrap_or_default()
    }
    fn accelerate(&mut self, key: K, evidence: SyncWake, now: Instant) -> bool {
        let entry = self.entry(key, now);
        crate::schedule::expedite(
            &entry.state,
            &mut entry.due,
            entry.not_before,
            evidence,
            now,
        )
    }
    fn begin(&mut self, key: K, pending: Option<EnvelopeInfo>, now: Instant) {
        let entry = self.entry(key, now);
        entry.recovered = false;
        if let Some(info) = pending {
            entry.push.attempted(info);
        } else {
            entry.push.repaired();
        }
    }
    fn record(
        &mut self,
        key: K,
        activity: SyncActivity,
        path: PathCapabilities,
        policy: SyncPolicy,
        now: Instant,
        jitter: u32,
    ) {
        let entry = self.entry(key, now);
        let tuning = policy.tuning(path);
        let delay = entry.state.delay_millis(tuning, activity, jitter);
        entry.failed = activity == SyncActivity::Failed;
        entry.recovered = false;
        entry.not_before = now + Duration::from_millis(tuning.active_poll_millis);
        entry.due = now + Duration::from_millis(delay);
    }
}

impl Backoffs<WorkKey> {
    /// A pair or work item skipped while its peer is busy keeps an entry, so
    /// the schedule returns to it once the peer is free rather than at the
    /// next sweep.
    fn hold(&mut self, key: &WorkKey, now: Instant) {
        let tracked = self.entries.iter().any(|entry| match (&entry.key, key) {
            (WorkKey::Sync(old), WorkKey::Sync(new)) => {
                old.group == new.group && old.peer == new.peer && old.identity == new.identity
            }
            (old, new) => old == new,
        });
        if !tracked {
            self.entry(key.clone(), now);
        }
    }

    fn observe(&mut self, key: &WorkKey) {
        let cycle = self.cycle;
        if let Some(entry) = self.entries.iter_mut().find(|entry| &entry.key == key) {
            entry.seen = cycle;
        }
    }

    /// A roster pair is the same pair across control heads and stores.
    fn observe_sync(&mut self, key: &SyncKey) {
        let cycle = self.cycle;
        for entry in &mut self.entries {
            if matches!(&entry.key, WorkKey::Sync(old)
                if old.group == key.group && old.peer == key.peer && old.identity == key.identity)
            {
                entry.seen = cycle;
            }
        }
    }

    /// Close a sweep. A clean sweep read every group and work page, so an idle
    /// entry it did not observe belongs to a departed pair or finished work.
    fn finish_cycle(&mut self, clean: bool, active: &[WorkKey]) {
        if clean {
            let cycle = self.cycle;
            self.entries
                .retain(|entry| entry.seen == cycle || active.contains(&entry.key));
        }
        self.cycle = self.cycle.wrapping_add(1);
    }

    /// The group of an idle pair whose time has come and whose remote identity
    /// is not already busy in another attempt.
    fn due_group(&self, active: &[WorkKey], now: Instant) -> Option<GroupId> {
        self.entries.iter().find_map(|entry| match &entry.key {
            WorkKey::Sync(key)
                if entry.wake_at(self.outbox) <= now && !peer_active(active, &entry.key) =>
            {
                Some(key.group)
            }
            WorkKey::Sync(_) | WorkKey::Enrollment(..) => None,
        })
    }

    fn next_due(&self, active: &[WorkKey]) -> Option<Instant> {
        self.entries
            .iter()
            .filter(|entry| {
                matches!(entry.key, WorkKey::Sync(_)) && !peer_active(active, &entry.key)
            })
            .map(|entry| entry.wake_at(self.outbox))
            .min()
    }

    fn raise(&mut self, rescan: Rescan) {
        self.rescan = self.rescan.max(rescan);
    }

    /// Enrollment work is listed only by a sweep, so its due time moves the
    /// next sweep forward, no sooner than one poll after the last. A raised
    /// rescan does too.
    fn sweep_by(&self, active: &[WorkKey], planned: Instant, last_sweep: Instant) -> Instant {
        let spaced = last_sweep + POLL;
        let work = self
            .entries
            .iter()
            .filter(|entry| {
                matches!(entry.key, WorkKey::Enrollment(..)) && !peer_active(active, &entry.key)
            })
            .map(|entry| entry.due.max(spaced))
            .min();
        let rescan = match self.rescan {
            Rescan::Nothing => None,
            Rescan::Delivery | Rescan::Commit => Some(spaced),
        };
        [Some(planned), work, rescan]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(planned)
    }

    /// After a direct visit, a due pair of `group` that was not admitted must
    /// not be visited again at once. With a fresh roster, a pair that left it
    /// is gone; any other retries after the poll delay.
    fn settle_visit(
        &mut self,
        group: GroupId,
        roster: Option<&[SyncKey]>,
        active: &[WorkKey],
        now: Instant,
    ) {
        if let Some(roster) = roster {
            self.entries.retain(|entry| match &entry.key {
                WorkKey::Sync(key) if key.group == group && !active.contains(&entry.key) => {
                    roster.iter().any(|candidate| {
                        candidate.peer == key.peer && candidate.identity == key.identity
                    })
                }
                WorkKey::Sync(_) | WorkKey::Enrollment(..) => true,
            });
        }
        let outbox = self.outbox;
        for entry in &mut self.entries {
            if !matches!(&entry.key, WorkKey::Sync(key) if key.group == group)
                || peer_active(active, &entry.key)
            {
                continue;
            }
            if entry.due <= now {
                entry.due = now + POLL;
            }
            if entry.probed != Some(outbox) && entry.not_before <= now {
                entry.not_before = now + POLL;
            }
        }
    }

    fn publish(&self, key: &WorkKey, active: bool) {
        let (Some((progress, generation)), WorkKey::Sync(key)) = (&self.progress, key) else {
            return;
        };
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.key == WorkKey::Sync(key.clone()))
        else {
            return;
        };
        let phase = if active {
            if entry.outbox == crate::OutboxObservation::Pending {
                SyncPhase::Connecting
            } else {
                SyncPhase::Synchronizing
            }
        } else if let Some(issue) = entry.issue {
            crate::progress::issue_phase(issue)
        } else if entry.failed {
            SyncPhase::RetryScheduled
        } else {
            SyncPhase::Waiting
        };
        progress.update(
            crate::progress::PeerSlot {
                generation: *generation,
                group: key.group,
                endpoint: key.peer,
                control: key.control,
                incarnation: key.incarnation,
            },
            phase,
            entry.outbox,
            (!active).then_some(entry.due),
            entry.state.failures(),
            entry.issue,
        );
    }

    fn recover(
        &mut self,
        hint: crate::schedule::RecoveryHint,
        configs: &[NetworkConfig],
        candidates: &[SyncKey],
        active: &[WorkKey],
        now: Instant,
    ) -> crate::schedule::RecoveryDisposition {
        use crate::schedule::RecoveryDisposition;
        if !configs.iter().any(|config| hint.current(config)) {
            return RecoveryDisposition::ScopeStale;
        }
        let Some(candidate) = candidates.iter().find(|key| {
            key.group == hint.group
                && key.control == hint.control
                && key.incarnation == hint.incarnation
                && key.peer == hint.peer
                && key.identity == hint.identity
        }) else {
            return RecoveryDisposition::CandidateMissing;
        };
        let key = WorkKey::Sync(candidate.clone());
        let occupied = peer_active(active, &key);
        self.align_sync(candidate);
        let entry = self.entry(key, now);
        entry.recovered |= entry.failed;
        if occupied {
            // Hold this exact-scope evidence until the shared physical-peer slot
            // is free. A later control/store change clears it in align_sync.
            return RecoveryDisposition::PeerActive;
        }
        if entry.failed {
            RecoveryDisposition::Credited
        } else {
            RecoveryDisposition::NotFailed
        }
    }

    /// Carry contact spacing and fresh-record watermarks across control heads.
    /// Only a different durable store incarnation invalidates cursor positions.
    fn align_sync(&mut self, key: &SyncKey) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| matches!(&entry.key,
            WorkKey::Sync(old) if old.group == key.group && old.peer == key.peer && old.identity == key.identity)) {
            if let WorkKey::Sync(old) = &entry.key {
                if old.control != key.control || old.incarnation != key.incarnation {
                    entry.recovered = false;
                }
                if old.incarnation != key.incarnation {
                    entry.push = crate::delivery::PushState::default();
                }
            }
            entry.key = WorkKey::Sync(key.clone());
        }
    }
    fn trace(&self, key: &WorkKey, decision: diagnostics::Decision) {
        let WorkKey::Sync(key) = key else { return };
        if let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.key == WorkKey::Sync(key.clone()))
        {
            diagnostics::schedule(
                &key.group.0,
                key.identity.as_bytes(),
                &entry.state,
                entry.due,
                entry.not_before,
                decision,
            );
        }
    }
}

struct AttemptResult {
    key: WorkKey,
    path: PathCapabilities,
    activity: SyncActivity,
    push_exchanged: bool,
    issue: Option<SyncIssue>,
    stored: Stored,
}
type Attempt = Pin<Box<dyn Future<Output = AttemptResult> + Send>>;

/// The running attempts, at most `MAX_IN_FLIGHT`, and the schedules their
/// completions update.
struct Pool {
    pending: FuturesUnordered<Attempt>,
    active: Vec<WorkKey>,
    backoff: Backoffs<WorkKey>,
    policy: SyncPolicy,
    jitter: u32,
}
impl Pool {
    fn new(client: &Client, policy: SyncPolicy, jitter: u32) -> Self {
        let mut backoff = Backoffs::new();
        backoff.progress = Some((Arc::clone(&client.progress), client.progress.generation()));
        Self {
            pending: FuturesUnordered::new(),
            active: Vec::with_capacity(MAX_IN_FLIGHT),
            backoff,
            policy,
            jitter,
        }
    }

    fn has_room(&self) -> bool {
        self.pending.len() < MAX_IN_FLIGHT
    }

    fn start(&mut self, key: WorkKey, attempt: Attempt) {
        self.active.push(key);
        self.pending.push(attempt);
    }

    fn complete(&mut self, result: AttemptResult) {
        self.active.retain(|key| key != &result.key);
        match result.stored {
            Stored::Envelopes => self.backoff.raise(Rescan::Delivery),
            Stored::Nothing => {}
        }
        let entry = self.backoff.entry(result.key.clone(), Instant::now());
        entry.issue = result.issue;
        if result.push_exchanged {
            entry.push.exchanged();
        }
        self.backoff.record(
            result.key.clone(),
            result.activity,
            result.path,
            self.policy,
            Instant::now(),
            next_jitter(&mut self.jitter),
        );
        self.backoff.publish(&result.key, false);
        self.backoff.trace(
            &result.key,
            diagnostics::Decision {
                category: "completed",
                activity: Some(result.activity),
                pending: None,
                fresh: false,
                repair: false,
                accelerated: false,
            },
        );
    }

    /// Database admission/refresh never stops polling an already active Link.
    async fn alongside<F: Future>(&mut self, action: F) -> F::Output {
        tokio::pin!(action);
        loop {
            tokio::select! {
                value = &mut action => return value,
                Some(result) = self.pending.next(), if !self.pending.is_empty() => {
                    self.complete(result);
                }
            }
        }
    }
}

// Jitter is scheduling only, not cryptographic randomness. Mix a per-owner seed
// with a counter so peers do not synchronise their idle/retry cycles.
pub(crate) fn next_jitter(state: &mut u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state
}

// One catalog candidate and one roster are owned at a time. These are work
// budgets, not catalog or membership caps. Continuations survive unrelated
// writes, control changes and disposable status/backoff cache eviction.
const CONFIG_PAGE: crate::PageLimits = crate::PageLimits {
    max_rows: 1,
    max_bytes: 65_536,
};

#[derive(Default)]
struct GroupTraversal {
    after: Option<GroupId>,
    selected: Option<GroupId>,
    next: Option<GroupId>,
    peer_after: Option<Endpoint>,
}
impl GroupTraversal {
    fn select(&mut self, page: crate::ConversationPage) -> Result<(), Error> {
        if page.items.len() > 1 {
            return Err(Error::Corrupt);
        }
        self.next = page.next;
        self.selected = page
            .items
            .into_iter()
            .find(|row| {
                row.ready && row.lifecycle == crate::GroupLifecycle::Active && row.control.is_some()
            })
            .map(|row| row.group);
        self.peer_after = None;
        if self.selected.is_none() {
            self.advance();
        }
        Ok(())
    }
    fn advance(&mut self) {
        self.after = self.next.take();
        self.selected = None;
        self.peer_after = None;
    }
    fn at_start(&self) -> bool {
        self.after.is_none() && self.selected.is_none()
    }
    fn unavailable(&mut self) {
        // A failed page read has not selected anything to skip. Retain its
        // exclusive cursor and retry after the ordinary poll delay.
        if self.selected.is_some() {
            self.advance();
        }
    }
    fn record_configuration(
        &mut self,
        progress: &crate::progress::ProgressTracker,
        result: Result<Option<NetworkConfig>, Error>,
    ) -> Option<NetworkConfig> {
        match result {
            Ok(config) => {
                // A catalog step observes one group, not the complete catalog.
                progress.configure(config.as_slice());
                config
            }
            Err(_) => {
                // One unavailable/deleted selection cannot block the rest of
                // the catalog, but its failure must not erase observed facts.
                if let Some(group) = self.selected {
                    progress.unavailable(group, SyncIssue::StorageUnavailable);
                }
                self.unavailable();
                None
            }
        }
    }
    fn visit(&mut self, peer: Endpoint) -> bool {
        if self.peer_after.is_some_and(|after| peer <= after) {
            return false;
        }
        self.peer_after = Some(peer);
        true
    }
    async fn configuration(&mut self, client: &Client) -> Result<Option<NetworkConfig>, Error> {
        if self.selected.is_none() {
            self.select(
                client
                    .conversations(self.after, CONFIG_PAGE)
                    .await
                    .map_err(Error::Api)?,
            )?;
        }
        let Some(group) = self.selected else {
            return Ok(None);
        };
        // Revalidate exact current control without resetting the endpoint
        // cursor. A newly inserted earlier peer is discovered on the next pass.
        let detail = client
            .conversation(group, CONFIG_PAGE)
            .await
            .map_err(Error::Api)?;
        if detail.lifecycle != crate::GroupLifecycle::Active {
            client.progress.forget(group);
            self.advance();
            return Ok(None);
        }
        let scoped = client.for_group(group).at_control(detail.control);
        scoped.maintain(SystemClock.now()).await?;
        let config = scoped.network_config().await?;
        Ok(Some(config))
    }
}

#[derive(Default)]
struct WorkTraversal {
    after: Option<crate::enrollment::WorkId>,
    next: Option<crate::enrollment::WorkId>,
    items: Vec<crate::enrollment::Work>,
    position: usize,
    loaded: bool,
}
impl WorkTraversal {
    fn select(&mut self, page: crate::enrollment::WorkPage) {
        self.items = page.items;
        self.next = page.next;
        self.position = 0;
        self.loaded = true;
    }
    fn finish(&mut self) {
        if self.loaded && self.position == self.items.len() {
            self.after = self.next.take();
            self.items.clear();
            self.loaded = false;
        }
    }
    fn at_start(&self) -> bool {
        self.after.is_none() && !self.loaded
    }
}

fn enrollment_page(limits: enrollment::Limits) -> Result<crate::PageLimits, Error> {
    let row = std::mem::size_of::<crate::enrollment::Work>()
        .checked_add(limits.max_frame_bytes)
        .ok_or(Error::Configuration)?;
    let bytes = row
        .checked_mul(MAX_IN_FLIGHT)
        .and_then(|bytes| bytes.checked_add(std::mem::size_of::<crate::enrollment::WorkPage>()))
        .ok_or(Error::Configuration)?;
    Ok(crate::PageLimits {
        max_rows: MAX_IN_FLIGHT as u32,
        max_bytes: u64::try_from(bytes).map_err(|_| Error::Configuration)?,
    })
}

#[cfg(test)]
mod tests;
