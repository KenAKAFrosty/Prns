//! Work this node starts: enrollment deliveries and sync with each peer.
use super::*;

pub(super) async fn outbound(
    lanes: &Lanes,
    recoveries: &crate::schedule::Recoveries,
    inbound_stored: &Notify,
) -> Result<(), Error> {
    let mut outbound = Outbound::new(lanes)?;
    loop {
        let now = Instant::now();
        let link_expiry = lanes.host.links.expire(now);
        if let Some(step) = outbound.next_step(recoveries, now) {
            outbound.step(step, lanes, recoveries).await;
        }
        outbound
            .wait(link_expiry, &lanes.client, recoveries, inbound_stored)
            .await;
    }
}

/// What the outbound lane keeps between steps.
struct Outbound {
    pool: Pool,
    work: WorkTraversal,
    groups: GroupTraversal,
    work_limit: crate::PageLimits,
    next_turn: Turn,
    sweep: Sweep,
}

/// Which kind of attempt the admission loop offers a free slot first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Enrollment,
    Sync,
}
impl Turn {
    fn other(self) -> Self {
        match self {
            Self::Enrollment => Self::Sync,
            Self::Sync => Self::Enrollment,
        }
    }
}

/// Between sweeps (`SWEEP_INTERVAL`) a due pair or an inbound hint loads only
/// its own group.
struct Sweep {
    due: Instant,
    last: Instant,
    /// Every catalog and work read of the current cycle succeeded.
    clean: bool,
}

/// What a step read before admitting attempts.
struct Loaded {
    config: Option<NetworkConfig>,
    config_read: bool,
    work_read: bool,
}

/// Whether a probed pair starts an attempt now, and with which pending
/// record (`None` repairs only).
enum Probe {
    Later,
    Start(Option<EnvelopeInfo>),
}

impl Outbound {
    fn new(lanes: &Lanes) -> Result<Self, Error> {
        let identity = lanes.host.identity()?;
        let jitter = u32::from_be_bytes(
            identity.as_bytes()[..4]
                .try_into()
                .map_err(|_| Error::Configuration)?,
        ) | 1;
        let now = Instant::now();
        Ok(Self {
            pool: Pool::new(&lanes.client, lanes.policy, jitter),
            work: WorkTraversal::default(),
            groups: GroupTraversal::default(),
            work_limit: enrollment_page(lanes.enrollment_limits)?,
            next_turn: Turn::Enrollment,
            sweep: Sweep {
                due: now,
                last: now,
                clean: true,
            },
        })
    }

    fn next_step(
        &mut self,
        recoveries: &crate::schedule::Recoveries,
        now: Instant,
    ) -> Option<Step> {
        let pool = &self.pool;
        self.sweep.due = pool
            .backoff
            .sweep_by(&pool.active, self.sweep.due, self.sweep.last);
        if !pool.has_room() {
            None
        } else if now >= self.sweep.due {
            Some(Step::Sweep)
        } else {
            recoveries
                .first_group()
                .or_else(|| pool.backoff.due_group(&pool.active, now))
                .map(Step::Visit)
        }
    }

    async fn step(&mut self, step: Step, lanes: &Lanes, recoveries: &crate::schedule::Recoveries) {
        if step == Step::Sweep && self.groups.at_start() && self.work.at_start() {
            self.pool.backoff.rescan = Rescan::Nothing;
        }
        let mut traversal = match step {
            Step::Sweep => std::mem::take(&mut self.groups),
            Step::Visit(group) => GroupTraversal {
                selected: Some(group),
                ..GroupTraversal::default()
            },
        };
        let loaded = self.load(step, &mut traversal, &lanes.client).await;
        let configs = loaded.config.as_slice();
        let candidates = candidates(configs);
        for candidate in &candidates {
            self.pool.backoff.observe_sync(candidate);
        }
        if let Some(group) = traversal.selected {
            for hint in recoveries.take_group(group) {
                hint.trace(self.pool.backoff.recover(
                    hint,
                    configs,
                    &candidates,
                    &self.pool.active,
                    Instant::now(),
                ));
            }
        }
        let work_before = self.work.position;
        self.admit(lanes, &mut traversal, &candidates).await;
        let work_progress =
            self.work.loaded && (self.work.items.is_empty() || self.work.position > work_before);
        self.work.finish();
        match step {
            Step::Sweep => {
                self.groups = traversal;
                self.finish_sweep(&candidates, &loaded, work_progress);
            }
            Step::Visit(group) => {
                // A failed read consumed no hint; it only accelerates.
                for hint in recoveries.take_group(group) {
                    hint.trace(crate::schedule::RecoveryDisposition::ScopeUnavailable);
                }
                self.pool.backoff.settle_visit(
                    group,
                    loaded.config_read.then_some(candidates.as_slice()),
                    &self.pool.active,
                    Instant::now(),
                );
            }
        }
    }

    /// A sweep's upkeep and enrollment work, then the traversal's group.
    async fn load(
        &mut self,
        step: Step,
        traversal: &mut GroupTraversal,
        client: &Client,
    ) -> Loaded {
        let work_was_loaded = self.work.loaded;
        let (work, work_limit) = (&mut self.work, self.work_limit);
        let config = self
            .pool
            .alongside(async {
                if step == Step::Sweep {
                    sweep_upkeep(client, work, work_limit).await;
                }
                tokio::time::timeout(STORE_WAIT, traversal.configuration(client)).await
            })
            .await;
        let work_read = self.work.loaded;
        if !work_was_loaded && work_read {
            for item in &self.work.items {
                self.pool.backoff.observe(&enrollment_key(item));
            }
        }
        let config_read = matches!(&config, Ok(Ok(_)));
        Loaded {
            config: traversal
                .record_configuration(&client.progress, config.unwrap_or(Err(Error::Unavailable))),
            config_read,
            work_read,
        }
    }

    /// Alternate control and content admission; both share the same bounded
    /// pool, while incoming jobs continue in separate futures.
    async fn admit(
        &mut self,
        lanes: &Lanes,
        traversal: &mut GroupTraversal,
        candidates: &[SyncKey],
    ) {
        while self.pool.has_room() {
            let mut selected = None;
            for turn in [self.next_turn, self.next_turn.other()] {
                selected = match turn {
                    Turn::Enrollment => self.next_enrollment(lanes),
                    Turn::Sync => self.next_sync(lanes, traversal, candidates).await,
                };
                if selected.is_some() {
                    self.next_turn = turn.other();
                    break;
                }
            }
            let Some((key, attempt)) = selected else {
                break;
            };
            self.pool.start(key, attempt);
        }
    }

    /// The next loaded work item whose recipient is idle and due.
    fn next_enrollment(&mut self, lanes: &Lanes) -> Option<(WorkKey, Attempt)> {
        while let Some(item) = self.work.items.get(self.work.position) {
            self.work.position += 1;
            let key = enrollment_key(item);
            if peer_active(&self.pool.active, &key) {
                self.pool.backoff.hold(&key, Instant::now());
                continue;
            }
            if !self.pool.backoff.due(&key, Instant::now()) {
                continue;
            }
            return Some((
                key.clone(),
                enrollment_attempt(lanes.clone(), item.clone(), key),
            ));
        }
        None
    }

    /// The next candidate past the traversal's position whose peer is idle
    /// and whose probe starts an attempt.
    async fn next_sync(
        &mut self,
        lanes: &Lanes,
        traversal: &mut GroupTraversal,
        candidates: &[SyncKey],
    ) -> Option<(WorkKey, Attempt)> {
        for candidate in candidates {
            if !traversal.visit(candidate.peer) {
                continue;
            }
            let key = WorkKey::Sync(candidate.clone());
            if peer_active(&self.pool.active, &key) {
                self.pool.backoff.hold(&key, Instant::now());
                continue;
            }
            self.pool.backoff.align_sync(candidate);
            if !self.pool.backoff.needs_probe(&key, Instant::now()) {
                continue;
            }
            if let Probe::Start(record) = self.pool.probe(&lanes.client, candidate, &key).await {
                return Some((
                    key.clone(),
                    sync_attempt(lanes.clone(), candidate.clone(), key, record),
                ));
            }
        }
        None
    }

    fn finish_sweep(&mut self, candidates: &[SyncKey], loaded: &Loaded, work_progress: bool) {
        let groups = &mut self.groups;
        if groups.selected.is_some()
            && candidates
                .last()
                .is_none_or(|last| groups.peer_after.is_some_and(|after| after >= last.peer))
        {
            groups.advance();
        }
        // Move through empty/filtered pages and exhausted working sets
        // promptly. The two active Link futures keep being polled during every
        // bounded store read. A step that filled the attempt pool before
        // reaching every candidate or loaded work item resumes as soon as a
        // slot frees.
        self.sweep.clean &= loaded.config_read && loaded.work_read;
        if groups.selected.is_some()
            || self.work.loaded
            || (loaded.config_read && groups.after.is_some())
            || (work_progress && self.work.after.is_some())
        {
            self.sweep.due = Instant::now();
            return;
        }
        // Only a sweep that read every group may conclude that an unseen pair
        // or work item is gone.
        self.pool
            .backoff
            .finish_cycle(self.sweep.clean, &self.pool.active);
        self.sweep.last = Instant::now();
        self.sweep.due = self.sweep.last
            + match (self.sweep.clean, self.pool.backoff.rescan) {
                (true, Rescan::Commit) => Duration::ZERO,
                (true, Rescan::Nothing) => SWEEP_INTERVAL,
                (true, Rescan::Delivery) | (false, _) => POLL,
            };
        self.sweep.clean = true;
    }

    /// Sleep until the earliest due pair, sweep or Link expiry. Attempts that
    /// completed during this step's store reads have moved those. While the
    /// bounded pool is full only a completion can start more work.
    async fn wait(
        &mut self,
        link_expiry: Option<Instant>,
        client: &Client,
        recoveries: &crate::schedule::Recoveries,
        inbound_stored: &Notify,
    ) {
        let now = Instant::now();
        let pool = &mut self.pool;
        self.sweep.due = pool
            .backoff
            .sweep_by(&pool.active, self.sweep.due, self.sweep.last);
        let mut wake_at = link_expiry.unwrap_or(now + SWEEP_INTERVAL);
        if pool.has_room() {
            wake_at = wake_at.min(self.sweep.due);
            if let Some(due) = pool.backoff.next_due(&pool.active) {
                wake_at = wake_at.min(due);
            }
        }
        tokio::select! {
            Some(result) = pool.pending.next(), if !pool.pending.is_empty() => {
                pool.complete(result);
            },
            _ = tokio::time::sleep_until(wake_at) => {},
            _ = client.wake.notified() => {
                pool.backoff.outbox = pool.backoff.outbox.wrapping_add(1);
                pool.backoff.raise(Rescan::Commit);
                self.sweep.due = Instant::now();
            },
            _ = recoveries.changed.notified() => {},
            _ = inbound_stored.notified() => pool.backoff.raise(Rescan::Delivery),
        }
    }
}

/// Maintenance, then the next page of enrollment work unless one is loaded.
async fn sweep_upkeep(client: &Client, work: &mut WorkTraversal, limit: crate::PageLimits) {
    crate::diagnostics::upkeep(
        crate::diagnostics::Event::Maintenance,
        tokio::time::timeout(STORE_WAIT, client.maintain(SystemClock.now())).await,
    );
    if work.loaded {
        return;
    }
    let Ok(now) = now_seconds() else {
        return;
    };
    match tokio::time::timeout(STORE_WAIT, client.enrollment_work(now, work.after, limit)).await {
        Ok(Ok(page)) => work.select(page),
        // A fixture-provisioned store has no enrollment carrier, so it has no
        // work.
        Ok(Err(Error::NotProvisioned)) => work.select(crate::enrollment::WorkPage {
            items: Vec::new(),
            next: None,
        }),
        Ok(Err(_)) | Err(_) => {}
    }
}

/// Every other reader of the loaded group, in endpoint order.
fn candidates(configs: &[NetworkConfig]) -> Vec<SyncKey> {
    let mut candidates: Vec<_> = configs
        .iter()
        .flat_map(|config| {
            config
                .peers
                .iter()
                .filter(|peer| peer.endpoint != config.local)
                .map(move |peer| SyncKey {
                    group: config.group,
                    peer: peer.endpoint,
                    identity: peer.identity,
                    control: config.control,
                    incarnation: config.incarnation,
                })
        })
        .collect();
    candidates.sort_unstable_by_key(|candidate| candidate.peer);
    candidates
}

impl Pool {
    /// Read the pair's pending outbox record, record what it shows and decide
    /// whether the pair starts an attempt now.
    async fn probe(&mut self, client: &Client, candidate: &SyncKey, key: &WorkKey) -> Probe {
        let push = self.backoff.push_state(key);
        let scoped = client
            .for_group(candidate.group)
            .at_control(candidate.control);
        let pending = match self
            .alongside(tokio::time::timeout(
                STORE_WAIT,
                push.pending(&scoped, candidate.peer, SystemClock.now()),
            ))
            .await
        {
            Ok(Ok(pending)) => pending,
            error => {
                let issue = match error {
                    Ok(Err(ref error)) => crate::progress::issue(error),
                    _ => SyncIssue::StorageUnavailable,
                };
                let entry = self.backoff.entry(key.clone(), Instant::now());
                entry.outbox = crate::OutboxObservation::Unknown;
                entry.issue = Some(issue);
                self.backoff.publish(key, false);
                return Probe::Later;
            }
        };
        let now = Instant::now();
        let fresh = self.observe_outbox(candidate, key, push, pending, now);
        self.backoff.publish(key, false);
        if !self.backoff.due(key, now) {
            return Probe::Later;
        }
        let selected = pending.filter(|_| !push.repair_due());
        self.backoff.begin(key.clone(), selected, now);
        self.backoff.publish(key, true);
        self.backoff.trace(
            key,
            diagnostics::Decision {
                category: "admitted",
                activity: None,
                pending: Some(pending.is_some()),
                fresh,
                repair: selected.is_none(),
                accelerated: false,
            },
        );
        Probe::Start(selected)
    }

    /// Store the probed outbox and, for new work or a recovered peer, bring
    /// the pair's next attempt forward. Returns whether the pending record is
    /// new to this pair.
    fn observe_outbox(
        &mut self,
        candidate: &SyncKey,
        key: &WorkKey,
        push: crate::delivery::PushState,
        pending: Option<EnvelopeInfo>,
        now: Instant,
    ) -> bool {
        self.backoff.entry(key.clone(), now).outbox = crate::OutboxObservation::of(pending);
        self.backoff.probed(key.clone(), now);
        let fresh = pending.is_some_and(|info| push.is_new(info));
        let recovered = std::mem::take(&mut self.backoff.entry(key.clone(), now).recovered);
        let mut accelerated = false;
        if let Some(evidence) = push.wake_evidence(pending, recovered) {
            accelerated = self.backoff.accelerate(key.clone(), evidence, now);
            if accelerated {
                self.backoff.trace(
                    key,
                    diagnostics::Decision {
                        category: if fresh {
                            "fresh_work"
                        } else if recovered {
                            "peer_recovered"
                        } else {
                            "pending_work"
                        },
                        activity: None,
                        pending: Some(true),
                        fresh,
                        repair: push.repair_due(),
                        accelerated,
                    },
                );
            }
        }
        if recovered {
            diagnostics::recovery(
                &candidate.group.0,
                candidate.identity.as_bytes(),
                crate::schedule::RecoveryDisposition::consumed(
                    pending.is_some(),
                    fresh,
                    accelerated,
                ),
            );
        }
        fresh
    }
}

pub(super) fn enrollment_attempt(
    lanes: Lanes,
    item: crate::enrollment::Work,
    key: WorkKey,
) -> Attempt {
    let Lanes {
        client,
        host,
        enrollment_destination: destination,
        enrollment_limits: limits,
        policy,
        ..
    } = lanes;
    Box::pin(async move {
        let mut path = PathCapabilities::default();
        diagnostics::emit(Event::EnrollmentAttempt, "started", item.frame.len());
        let result = async {
            let network = host
                .enrollment(destination, limits)
                .and_then(|network| network.with_sync_policy(policy))
                .map_err(carrier_error)?;
            path = network
                .path_capabilities(item.recipient)
                .await
                .unwrap_or_default();
            let (response, measured) = network
                .exchange_with_capabilities(item.recipient, &item.frame)
                .await
                .map_err(carrier_error)?;
            path = measured;
            tokio::time::timeout(
                STORE_WAIT,
                client.enrollment_complete(item.id, response, now_seconds()?),
            )
            .await
            .map_err(|_| Error::Unavailable)?
        }
        .await;
        AttemptResult {
            key,
            path,
            push_exchanged: false,
            issue: None,
            // Enrollment progress already wakes a sweep through the client.
            stored: Stored::Nothing,
            activity: match result {
                Ok(crate::enrollment::CompletionActivity::Progress) => {
                    diagnostics::emit(Event::EnrollmentOutcome, "progress", item.frame.len());
                    SyncActivity::Progress
                }
                Ok(crate::enrollment::CompletionActivity::Idle) => {
                    diagnostics::emit(Event::EnrollmentOutcome, "idle", item.frame.len());
                    SyncActivity::Idle
                }
                Err(error) => {
                    diagnostics::emit(
                        Event::EnrollmentOutcome,
                        diagnostics::error_category(&error),
                        item.frame.len(),
                    );
                    SyncActivity::Failed
                }
            },
        }
    })
}

pub(super) fn sync_attempt(
    lanes: Lanes,
    candidate: SyncKey,
    key: WorkKey,
    pending: Option<EnvelopeInfo>,
) -> Attempt {
    Box::pin(async move {
        let mut path = PathCapabilities::default();
        let mut trace = diagnostics::AttemptTrace::start(
            "outbound",
            &candidate.group.0,
            candidate.identity.as_bytes(),
        );
        let result = sync_once(&lanes, &candidate, &mut path, &mut trace, pending).await;
        trace.finish(match &result {
            Ok(report) => match report.activity {
                SyncActivity::Progress => "progress",
                SyncActivity::Idle => "idle",
                SyncActivity::Failed => "failed",
            },
            Err(error) => diagnostics::error_category(error),
        });
        AttemptResult {
            key,
            path,
            push_exchanged: result.as_ref().is_ok_and(|report| report.push_exchanged),
            stored: result
                .as_ref()
                .map_or(Stored::Nothing, |report| report.stored),
            issue: match &result {
                Ok(report) => report.issue,
                Err(error) => Some(crate::progress::issue(error)),
            },
            activity: result
                .map(|report| report.activity)
                .unwrap_or_else(|error| {
                    diagnostics::emit(Event::SyncOutcome, diagnostics::error_category(&error), 0);
                    SyncActivity::Failed
                }),
        }
    })
}

pub(super) async fn sync_once(
    lanes: &Lanes,
    key: &SyncKey,
    path: &mut PathCapabilities,
    trace: &mut diagnostics::AttemptTrace,
    pending: Option<EnvelopeInfo>,
) -> Result<crate::runner::AttemptReport, Error> {
    let (client, host) = (&lanes.client, &lanes.host);
    let (destination, limits, policy) = (lanes.sync_destination, lanes.limits, lanes.policy);
    let config = client
        .for_group(key.group)
        .at_control(key.control)
        .network_config()
        .await?;
    if config.group != key.group
        || config.control != key.control
        || config.incarnation != key.incarnation
    {
        return Err(Error::Configuration);
    }
    let network = network(host, destination, limits, policy, &config).await?;
    let binding = network.peer(key.peer).ok_or(Error::Configuration)?;
    *path = network.path_capabilities(binding).await.unwrap_or_default();
    let mut store = storage(client, config);
    trace.phase("receipt_repair", "started");
    store.client.repair_receipts().await?;
    trace.phase("receipt_repair", "complete");
    let options = SyncOptions {
        incarnation: store.config.incarnation,
        clock: SystemClock.now(),
        budget: BUDGET,
    };
    trace.phase(
        "exchange",
        if pending.is_some() { "push" } else { "repair" },
    );
    let report = exchange(&network, &mut store, key.peer, options, pending, POLL).await?;
    *path = report.path;
    trace.phase("checkpoint", "complete");
    Ok(report)
}
