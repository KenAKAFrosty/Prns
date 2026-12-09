#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;

fn ordered_group(number: usize) -> GroupId {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&(number as u64).to_be_bytes());
    GroupId(bytes)
}
fn summary_page(
    group: GroupId,
    next: Option<GroupId>,
    config: &NetworkConfig,
) -> crate::ConversationPage {
    crate::ConversationPage {
        items: vec![crate::ConversationSummary {
            group,
            title: String::new(),
            owner_identity: None,
            lifecycle: crate::GroupLifecycle::Active,
            ready: true,
            member_count: 2,
            control: Some(config.control),
            capabilities: crate::ConversationCapabilities::for_state(
                None,
                config.local_reticulum_identity,
                crate::GroupLifecycle::Active,
                true,
                2,
            ),
        }],
        next,
    }
}

#[test]
fn group_traversal_exceeds_disposable_status_capacity_without_evicting_backoffs() {
    let mut cursor = GroupTraversal::default();
    let mut backoff = Backoffs::new();
    let progress = Arc::new(crate::progress::ProgressTracker::default());
    let _lease = progress.start().unwrap();
    let (_, mut config, _) = recovery_scope();
    // Deliberately exceeds the disposable status table, with two full
    // passes. Every live group keeps its scheduling evidence.
    let count = 297;
    for _ in 0..2 {
        for index in 0..count {
            let group = ordered_group(index + 1);
            assert_eq!(cursor.after, (index > 0).then(|| ordered_group(index)));
            config.group = group;
            cursor
                .select(summary_page(
                    group,
                    (index + 1 < count).then_some(group),
                    &config,
                ))
                .unwrap();
            progress.configure(std::slice::from_ref(&config));
            backoff.entry(group, Instant::now());
            assert_eq!(cursor.selected, Some(group));
            assert!(cursor.visit(config.peers[0].endpoint));
            assert!(!cursor.visit(config.peers[0].endpoint));
            cursor.advance();
        }
        assert!(cursor.after.is_none());
        assert_eq!(backoff.entries.len(), count);
    }
}

#[test]
fn failed_configuration_read_preserves_issue_across_unrelated_empty_steps() {
    let (_, config, _) = recovery_scope();
    let group = config.group;
    let progress = Arc::new(crate::progress::ProgressTracker::default());
    let _lease = progress.start().unwrap();
    let mut cursor = GroupTraversal::default();
    cursor
        .select(summary_page(group, Some(group), &config))
        .unwrap();
    assert!(cursor
        .record_configuration(&progress, Ok(Some(config)))
        .is_some());
    assert_eq!(progress.snapshot(group).peers.len(), 1);
    assert!(cursor
        .record_configuration(&progress, Err(Error::Unavailable))
        .is_none());
    let failed = progress.snapshot(group);
    assert_eq!(failed.coverage, crate::PeerCoverage::Complete);
    assert_eq!(failed.peers.len(), 1);
    assert_eq!(
        failed.peers[0].last_issue,
        Some(SyncIssue::StorageUnavailable)
    );
    assert_eq!(cursor.after, Some(group));
    assert!(cursor.selected.is_none());
    assert!(cursor.record_configuration(&progress, Ok(None)).is_none());
    let empty = progress.snapshot(group);
    assert_eq!(empty.coverage, crate::PeerCoverage::Complete);
    assert_eq!(
        empty.peers[0].last_issue,
        Some(SyncIssue::StorageUnavailable)
    );
}

#[test]
fn endpoint_cursor_survives_control_and_roster_changes_until_group_exhaustion() {
    let (_, mut config, _) = recovery_scope();
    let mut cursor = GroupTraversal::default();
    cursor
        .select(summary_page(config.group, None, &config))
        .unwrap();
    let peer = |byte| Endpoint {
        id: prns_groups_core::EndpointId([byte; 32]),
        ..config.local
    };
    assert!(cursor.visit(peer(2)));
    config.control.head = prns_groups_core::ControlId([99; 32]);
    // A refreshed current roster inserts an earlier endpoint and removes
    // the old one. Re-reading control does not restart this ordered range.
    assert!(!cursor.visit(peer(1)));
    assert!(cursor.visit(peer(3)));
    assert!(!cursor.visit(peer(2)));
    cursor.advance();
    cursor
        .select(summary_page(config.group, None, &config))
        .unwrap();
    assert!(
        cursor.visit(peer(1)),
        "earlier insertion appears on the next traversal"
    );
}

#[test]
fn unavailable_page_retains_cursor_but_unavailable_exact_group_does_not_block_following_groups() {
    let (_, config, _) = recovery_scope();
    let mut cursor = GroupTraversal {
        after: Some(ordered_group(3)),
        ..Default::default()
    };
    cursor.unavailable();
    assert_eq!(cursor.after, Some(ordered_group(3)));
    let group = ordered_group(4);
    cursor
        .select(summary_page(group, Some(group), &config))
        .unwrap();
    cursor.unavailable();
    assert_eq!(cursor.after, Some(group));
    assert!(cursor.selected.is_none());
}

#[test]
fn empty_filtered_pages_advance_and_work_page_is_not_skipped_mid_batch() {
    let mut groups = GroupTraversal::default();
    groups
        .select(crate::ConversationPage {
            items: Vec::new(),
            next: Some(ordered_group(4)),
        })
        .unwrap();
    assert_eq!(groups.after, Some(ordered_group(4)));
    assert!(groups.selected.is_none());
    let mut work = WorkTraversal::default();
    work.select(crate::enrollment::WorkPage {
        items: Vec::new(),
        next: Some(crate::enrollment::WorkId([1; 32])),
    });
    work.finish();
    assert_eq!(work.after, Some(crate::enrollment::WorkId([1; 32])));
    assert!(!work.loaded);
    work.select(crate::enrollment::WorkPage {
        items: vec![crate::enrollment::Work {
            id: crate::enrollment::WorkId([2; 32]),
            recipient: prns_host::IdentityHash::new([3; 16]),
            frame: vec![4],
        }],
        next: None,
    });
    work.finish();
    assert!(
        work.loaded,
        "an unvisited row stays in the bounded working set"
    );
    assert_eq!(work.after, Some(crate::enrollment::WorkId([1; 32])));
    work.position += 1;
    work.finish();
    assert!(!work.loaded);
    assert!(work.after.is_none());
}

#[test]
fn one_identity_cannot_occupy_both_slots_through_control_and_multiple_groups() {
    let bob = prns_host::IdentityHash::new([2; 16]);
    let carol = prns_host::IdentityHash::new([3; 16]);
    let active = vec![WorkKey::Enrollment(
        crate::enrollment::WorkId([1; 32]),
        [2; 32],
        bob,
    )];
    // A distinct control action to Bob still shares Bob's bounded slot.
    assert!(peer_active(
        &active,
        &WorkKey::Enrollment(crate::enrollment::WorkId([3; 32]), [4; 32], bob)
    ));
    assert!(!peer_active(
        &active,
        &WorkKey::Enrollment(crate::enrollment::WorkId([5; 32]), [6; 32], carol)
    ));
    let endpoint = Endpoint {
        id: prns_groups_core::EndpointId([7; 32]),
        incarnation: prns_groups_core::EndpointIncarnation::new(1).unwrap(),
    };
    let control = ControlReference {
        era: prns_groups_core::AuthorizationEra(prns_groups_core::ControlId([8; 32])),
        head: prns_groups_core::ControlId([8; 32]),
    };
    for group in [GroupId([1; 32]), GroupId([2; 32])] {
        assert!(peer_active(
            &active,
            &WorkKey::Sync(SyncKey {
                group,
                peer: endpoint,
                identity: bob,
                control,
                incarnation: prns_groups_store::StoreIncarnation::new([1; 24]).unwrap(),
            })
        ));
    }
}

#[tokio::test]
async fn failing_work_backs_off_without_delaying_unrelated_work() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let policy = SyncPolicy::default();
    let path = PathCapabilities::default();
    let first = Duration::from_millis(policy.tuning(path).retry_initial_millis);
    let maximum = Duration::from_millis(policy.tuning(path).retry_max_millis);
    backoff.record(1, SyncActivity::Failed, path, policy, now, 0);
    assert!(!backoff.due(&1, now));
    assert!(backoff.due(&2, now));
    assert!(backoff.due(&1, now + first));
    for _ in 0..32 {
        backoff.record(1, SyncActivity::Failed, path, policy, now, 0);
    }
    assert!(!backoff.accelerate(1, SyncWake::PendingWork, now));
    assert!(!backoff.due(&1, now + maximum - Duration::from_millis(1)));
    assert!(backoff.due(&1, now + maximum));
    backoff.record(1, SyncActivity::Progress, path, policy, now, 0);
    assert!(backoff.due(&1, now + first));
}

#[test]
fn work_skipped_for_a_busy_peer_is_revisited_once_the_peer_is_free() {
    let mut backoff = Backoffs::new();
    let last = Instant::now();
    let planned = last + SWEEP_INTERVAL;
    let busy = pair(1, 1);
    let active = vec![WorkKey::Sync(busy.clone())];
    let work = WorkKey::Enrollment(crate::enrollment::WorkId([1; 32]), [2; 32], busy.identity);
    let mut moved = busy.clone();
    moved.group = GroupId([2; 32]);
    backoff.hold(&work, last);
    backoff.hold(&WorkKey::Sync(moved.clone()), last);
    assert_eq!(backoff.sweep_by(&active, planned, last), planned);
    assert_eq!(backoff.due_group(&active, last), None);
    assert_eq!(backoff.sweep_by(&[], planned, last), last + POLL);
    assert_eq!(backoff.due_group(&[], last), Some(moved.group));
    backoff.hold(&WorkKey::Sync(moved), last);
    assert_eq!(backoff.entries.len(), 2);
}

#[test]
fn a_change_raised_during_a_sweep_keeps_the_next_one_close_until_it_starts() {
    let mut backoff = Backoffs::<WorkKey>::new();
    let last = Instant::now();
    let planned = last + SWEEP_INTERVAL;
    assert_eq!(backoff.sweep_by(&[], planned, last), planned);
    backoff.raise(Rescan::Commit);
    backoff.raise(Rescan::Delivery);
    assert_eq!(backoff.rescan, Rescan::Commit);
    assert_eq!(backoff.sweep_by(&[], planned, last), last + POLL);
    assert_eq!(backoff.sweep_by(&[], planned, last), last + POLL);
}

#[tokio::test]
async fn retained_work_wakes_idle_peers_without_bypassing_minimum_spacing() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let policy = SyncPolicy::default();
    let path = PathCapabilities::default();
    backoff.record(1, SyncActivity::Idle, path, policy, now, 0);
    assert!(backoff.accelerate(1, SyncWake::PendingWork, now));
    assert!(!backoff.due(&1, now));
    assert!(backoff.due(
        &1,
        now + Duration::from_millis(policy.tuning(path).active_poll_millis)
    ));
}

#[tokio::test]
async fn blocked_storage_probe_keeps_active_network_attempts_progressing() {
    let key = WorkKey::Enrollment(
        crate::enrollment::WorkId([1; 32]),
        [2; 32],
        prns_host::IdentityHash::new([3; 16]),
    );
    let (complete, unblock) = tokio::sync::oneshot::channel();
    let mut pool = Pool {
        pending: FuturesUnordered::new(),
        active: Vec::new(),
        backoff: Backoffs::new(),
        policy: SyncPolicy::default(),
        jitter: 1,
    };
    pool.start(
        key.clone(),
        Box::pin(async move {
            let _ = complete.send(());
            AttemptResult {
                key,
                path: PathCapabilities::default(),
                activity: SyncActivity::Progress,
                push_exchanged: true,
                issue: None,
                stored: Stored::Nothing,
            }
        }),
    );
    tokio::time::timeout(
        Duration::from_secs(1),
        pool.alongside(async {
            unblock.await.unwrap();
        }),
    )
    .await
    .unwrap();
    assert!(pool.active.is_empty());
    assert!(pool.pending.is_empty());
    assert_eq!(pool.backoff.entries.len(), 1);
}

fn envelope(position: u64) -> EnvelopeInfo {
    EnvelopeInfo {
        position: prns_groups_service::InventoryCursor(position),
        id: prns_groups_service::EnvelopeId([1; 32]),
        kind: prns_groups_service::InventoryKind::Record,
        record: prns_groups_service::RecordId([2; 32]),
        bytes: 128,
    }
}

fn recovery_scope() -> (SyncKey, NetworkConfig, crate::schedule::RecoveryHint) {
    let peer = Endpoint {
        id: prns_groups_core::EndpointId([2; 32]),
        incarnation: prns_groups_core::EndpointIncarnation::new(1).unwrap(),
    };
    let identity = prns_host::IdentityHash::new([3; 16]);
    let key = SyncKey {
        group: GroupId([1; 32]),
        peer,
        identity,
        control: ControlReference {
            head: prns_groups_core::ControlId([4; 32]),
            era: prns_groups_core::AuthorizationEra(prns_groups_core::ControlId([4; 32])),
        },
        incarnation: prns_groups_store::StoreIncarnation::new([5; 24]).unwrap(),
    };
    let config = NetworkConfig {
        group: key.group,
        control: key.control,
        incarnation: key.incarnation,
        local: Endpoint {
            id: prns_groups_core::EndpointId([6; 32]),
            ..peer
        },
        local_reticulum_identity: prns_host::IdentityHash::new([7; 16]),
        readers: vec![peer],
        peers: vec![prns_groups_reticulum::Peer {
            endpoint: peer,
            identity,
            destination: prns_host::DestinationHash::new([8; 16]),
        }],
    };
    let hint = crate::schedule::RecoveryHint {
        group: key.group,
        control: key.control,
        incarnation: key.incarnation,
        peer,
        identity,
    };
    (key, config, hint)
}

#[test]
fn unrelated_group_cannot_accelerate_but_exact_hint_waits_for_busy_peer_slot() {
    use crate::schedule::RecoveryDisposition as D;
    let (candidate, config, hint) = recovery_scope();
    let now = Instant::now();
    let key = WorkKey::Sync(candidate.clone());
    let mut backoff = Backoffs::new();
    for position in 1..=4 {
        backoff.begin(key.clone(), Some(envelope(position)), now);
        backoff.entry(key.clone(), now).push.exchanged();
    }
    for _ in 0..8 {
        backoff.record(
            key.clone(),
            SyncActivity::Failed,
            PathCapabilities::default(),
            SyncPolicy::default(),
            now,
            0,
        );
    }
    assert_eq!(
        backoff.entry(key.clone(), now).due,
        now + Duration::from_secs(300)
    );
    let other = SyncKey {
        group: GroupId([9; 32]),
        ..candidate.clone()
    };
    let other_config = NetworkConfig {
        group: other.group,
        ..config.clone()
    };
    let other_hint = crate::schedule::RecoveryHint {
        group: other.group,
        ..hint
    };
    let configs = [config, other_config];
    let candidates = [candidate.clone(), other.clone()];
    assert_eq!(
        backoff.recover(other_hint, &configs, &candidates, &[], now),
        D::NotFailed
    );
    assert!(!backoff.entry(key.clone(), now).recovered);
    assert_eq!(
        backoff.recover(hint, &configs, &candidates, &[WorkKey::Sync(other)], now),
        D::PeerActive
    );
    assert!(backoff.entry(key.clone(), now).recovered);
    assert!(!backoff.accelerate(key.clone(), SyncWake::PendingWork, now));
    assert!(!backoff.due(&key, now + Duration::from_secs(299)));
    // The other group's attempt has now finished. No second inbound hint
    // is required: the already authenticated exact-scope evidence survived.
    let recovered = std::mem::take(&mut backoff.entry(key.clone(), now).recovered);
    let push = backoff.push_state(&key);
    let evidence = push.wake_evidence(Some(envelope(4)), recovered).unwrap();
    assert_eq!(evidence, SyncWake::PeerRecovered);
    assert!(backoff.accelerate(key.clone(), evidence, now));
    assert!(!backoff.due(&key, now + Duration::from_secs(14)));
    assert!(backoff.due(&key, now + Duration::from_secs(15)));
    assert_eq!(backoff.entry(key.clone(), now).state.failures(), 8);
    assert!(backoff.push_state(&key).repair_due());
    backoff.record(
        key.clone(),
        SyncActivity::Failed,
        PathCapabilities::default(),
        SyncPolicy::default(),
        now + Duration::from_secs(15),
        0,
    );
    assert_eq!(backoff.entry(key.clone(), now).state.failures(), 9);
    assert!(!backoff.due(&key, now + Duration::from_secs(314)));
    assert!(backoff.due(&key, now + Duration::from_secs(315)));
}

#[test]
fn raw_recovery_dispositions_keep_authorization_and_current_candidate_fences() {
    use crate::schedule::RecoveryDisposition as D;
    let (candidate, config, hint) = recovery_scope();
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let candidates = [candidate];
    assert_eq!(
        backoff.recover(hint, &[], &candidates, &[], now),
        D::ScopeStale
    );
    let configs = [config];
    assert_eq!(
        backoff.recover(hint, &configs, &[], &[], now),
        D::CandidateMissing
    );
    for stale in [
        crate::schedule::RecoveryHint {
            group: GroupId([10; 32]),
            ..hint
        },
        crate::schedule::RecoveryHint {
            control: ControlReference {
                head: prns_groups_core::ControlId([10; 32]),
                ..hint.control
            },
            ..hint
        },
        crate::schedule::RecoveryHint {
            incarnation: prns_groups_store::StoreIncarnation::new([10; 24]).unwrap(),
            ..hint
        },
        crate::schedule::RecoveryHint {
            identity: prns_host::IdentityHash::new([10; 16]),
            ..hint
        },
    ] {
        assert_eq!(
            backoff.recover(stale, &configs, &candidates, &[], now),
            D::ScopeStale
        );
    }
    assert!(backoff.entries.is_empty());
    assert_eq!(
        backoff.recover(hint, &configs, &candidates, &[], now),
        D::NotFailed
    );
    assert!(!backoff.entries[0].recovered);
}

#[test]
fn fresh_work_shortens_failures_at_floor_without_erasing_exponent() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let policy = SyncPolicy::default();
    let path = PathCapabilities::default();
    let floor = now + Duration::from_secs(15);
    for _ in 0..8 {
        backoff.record(1, SyncActivity::Failed, path, policy, now, 0);
    }
    backoff.begin(1, Some(envelope(1)), now);
    let push = backoff.push_state(&1);
    assert!(!push.is_new(envelope(1)));
    assert!(push.is_new(envelope(2)));
    assert!(!backoff.accelerate(1, SyncWake::PendingWork, now));
    assert!(backoff.accelerate(1, SyncWake::FreshWork, now));
    assert!(!backoff.due(&1, floor - Duration::from_millis(1)));
    assert!(backoff.due(&1, floor));
    assert!(!backoff.accelerate(1, SyncWake::PeerRecovered, now));
    backoff.record(1, SyncActivity::Failed, path, policy, floor, 0);
    assert!(!backoff.due(&1, floor + Duration::from_secs(299)));
    assert!(backoff.due(&1, floor + Duration::from_secs(300)));
}

#[test]
fn repair_with_pending_work_resumes_at_floor_but_keeps_four_push_fence() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    for position in 1..=4 {
        backoff.begin(1, Some(envelope(position)), now);
        backoff.entry(1, now).push.exchanged();
    }
    assert!(backoff.push_state(&1).repair_due());
    backoff.begin(1, None, now);
    assert!(!backoff.push_state(&1).repair_due());
    backoff.record(
        1,
        SyncActivity::Idle,
        PathCapabilities::default(),
        SyncPolicy::default(),
        now,
        0,
    );
    assert!(backoff.accelerate(1, SyncWake::PendingWork, now));
    assert!(!backoff.due(&1, now + Duration::from_secs(14)));
    assert!(backoff.due(&1, now + Duration::from_secs(15)));
    assert!(!backoff.push_state(&1).is_new(envelope(4)));
}

#[test]
fn control_changes_preserve_retry_watermark_and_spacing() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let mut candidate = SyncKey {
        group: GroupId([1; 32]),
        peer: Endpoint {
            id: prns_groups_core::EndpointId([2; 32]),
            incarnation: prns_groups_core::EndpointIncarnation::new(1).unwrap(),
        },
        identity: prns_host::IdentityHash::new([3; 16]),
        control: ControlReference {
            head: prns_groups_core::ControlId([4; 32]),
            era: prns_groups_core::AuthorizationEra(prns_groups_core::ControlId([4; 32])),
        },
        incarnation: prns_groups_store::StoreIncarnation::new([5; 24]).unwrap(),
    };
    let old = WorkKey::Sync(candidate.clone());
    backoff.begin(old.clone(), Some(envelope(10)), now);
    for _ in 0..10 {
        backoff.record(
            old.clone(),
            SyncActivity::Failed,
            PathCapabilities::default(),
            SyncPolicy::default(),
            now,
            0,
        );
    }
    for head in 6..30 {
        // A validated hint can remain queued after a stale-control store
        // read fails. It must not cross the next authorization scope.
        backoff.entries[0].recovered = true;
        candidate.control.head = prns_groups_core::ControlId([head; 32]);
        backoff.align_sync(&candidate);
        assert!(
            !backoff.entries[0].recovered,
            "control change retained stale recovery credit"
        );
        let key = WorkKey::Sync(candidate.clone());
        assert!(!backoff.push_state(&key).is_new(envelope(10)));
        assert!(!backoff.accelerate(key.clone(), SyncWake::PendingWork, now));
        assert!(!backoff.due(&key, now + Duration::from_secs(299)));
    }
    assert_eq!(backoff.entries.len(), 1);
    backoff.entries[0].recovered = true;
    candidate.incarnation = prns_groups_store::StoreIncarnation::new([9; 24]).unwrap();
    backoff.align_sync(&candidate);
    assert!(
        !backoff.entries[0].recovered,
        "store change retained stale recovery credit"
    );
    let key = WorkKey::Sync(candidate);
    assert!(backoff.push_state(&key).is_new(envelope(1)));
    assert!(backoff.accelerate(key.clone(), SyncWake::FreshWork, now));
    assert!(!backoff.due(&key, now + Duration::from_secs(14)));
    assert!(backoff.due(&key, now + Duration::from_secs(15)));
}

fn pair(group: u8, peer: u8) -> SyncKey {
    let (mut key, _, _) = recovery_scope();
    key.group = GroupId([group; 32]);
    key.peer.id = prns_groups_core::EndpointId([peer; 32]);
    key.identity = prns_host::IdentityHash::new([peer; 16]);
    key
}

#[tokio::test]
async fn churn_does_not_grow_scheduling_memory_without_bound() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let departed: Vec<_> = (0..64).map(|peer| pair(1, peer)).collect();
    for key in &departed {
        backoff.record(
            WorkKey::Sync(key.clone()),
            SyncActivity::Failed,
            PathCapabilities::default(),
            SyncPolicy::default(),
            now,
            0,
        );
    }
    backoff.finish_cycle(true, &[]);
    // The next sweep observes only one remaining pair. An unclean sweep
    // proves nothing about the rest and keeps their back-off.
    let kept = pair(1, 0);
    backoff.observe_sync(&kept);
    backoff.finish_cycle(false, &[]);
    assert_eq!(backoff.entries.len(), departed.len());
    backoff.observe_sync(&kept);
    let busy = WorkKey::Sync(pair(1, 9));
    backoff.finish_cycle(true, std::slice::from_ref(&busy));
    assert_eq!(
        backoff
            .entries
            .iter()
            .map(|entry| (entry.key.clone(), entry.state.failures()))
            .collect::<Vec<_>>(),
        [(WorkKey::Sync(kept), 1), (busy, 1)]
    );
}

#[test]
fn idle_pairs_touch_storage_only_when_due_recovered_or_after_a_commit() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let key = WorkKey::Sync(pair(1, 2));
    assert!(
        backoff.needs_probe(&key, now),
        "an unknown pair probes once"
    );
    backoff.probed(key.clone(), now);
    backoff.record(
        key.clone(),
        SyncActivity::Idle,
        PathCapabilities::default(),
        SyncPolicy::default(),
        now,
        0,
    );
    let later = now + Duration::from_secs(30);
    assert!(!backoff.needs_probe(&key, later));
    backoff.outbox = backoff.outbox.wrapping_add(1);
    let spacing = now + Duration::from_millis(SyncPolicy::default().constrained_poll_millis);
    assert!(
        !backoff.needs_probe(&key, now + Duration::from_secs(1)),
        "a local commit within the spacing waits for it"
    );
    assert_eq!(backoff.next_due(&[]), Some(spacing));
    assert_eq!(backoff.due_group(&[], spacing), Some(GroupId([1; 32])));
    assert!(backoff.needs_probe(&key, later), "a local commit");
    backoff.probed(key.clone(), later);
    assert!(!backoff.needs_probe(&key, later));
    backoff.entry(key.clone(), later).recovered = true;
    assert!(backoff.needs_probe(&key, later), "an inbound hint");
    backoff.entry(key.clone(), later).recovered = false;
    assert!(
        backoff.needs_probe(&key, now + Duration::from_secs(60)),
        "due"
    );
}

#[test]
fn due_visits_skip_busy_identities_and_never_spin_on_unadmitted_pairs() {
    let mut backoff = Backoffs::new();
    let now = Instant::now();
    let (busy, idle, departed) = (pair(1, 2), pair(2, 3), pair(2, 4));
    for key in [&busy, &idle, &departed] {
        backoff.entry(WorkKey::Sync(key.clone()), now);
    }
    // Group 1's only pair shares an identity with an attempt in flight.
    let active = [WorkKey::Sync(SyncKey {
        group: GroupId([9; 32]),
        ..busy.clone()
    })];
    assert_eq!(backoff.due_group(&active, now), Some(idle.group));
    assert_eq!(backoff.next_due(&active), Some(now));
    // The visit's fresh roster no longer lists one pair; the other was due
    // but not admitted and retries after the poll delay.
    backoff.settle_visit(idle.group, Some(std::slice::from_ref(&idle)), &active, now);
    assert_eq!(
        backoff
            .entries
            .iter()
            .map(|entry| (entry.key.clone(), entry.due))
            .collect::<Vec<_>>(),
        [
            (WorkKey::Sync(busy), now),
            (WorkKey::Sync(idle.clone()), now + POLL)
        ]
    );
    assert_eq!(backoff.due_group(&active, now), None);
    // A failed read keeps every pair and still defers the retry.
    backoff.entry(WorkKey::Sync(idle.clone()), now).due = now;
    backoff.settle_visit(idle.group, None, &active, now);
    assert_eq!(backoff.entries.len(), 2);
    assert_eq!(backoff.next_due(&active), Some(now + POLL));
}

struct DeferredOwner(mpsc::UnboundedSender<crate::Job>, crate::InputBudget);
impl crate::Submit for DeferredOwner {
    fn input_budget(&self) -> &crate::InputBudget {
        &self.1
    }
    fn submit(&self, job: crate::Job) -> Result<(), Error> {
        self.0.send(job).map_err(|_| Error::Unavailable)
    }
}

#[tokio::test]
async fn stop_drops_the_waiter_but_preserves_the_admitted_owner_job_and_host() {
    use prns_host::{
        DestinationConfig, HostConfig, HostRole, IdentityConfig, PersistenceConfig, PrnsLimits,
    };
    let sync_limits = Limits {
        max_frame_bytes: 8192,
        max_page_items: 8,
        max_peers: 16,
        inbound_jobs: 8,
        exchange_timeout: Duration::from_secs(1),
    };
    let enrollment_limits = enrollment::Limits {
        max_frame_bytes: enrollment::MAX_FRAME_BYTES,
        inbound_jobs: 8,
        exchange_timeout: Duration::from_secs(1),
    };
    let host = prns_host_runtime::owner::OwnedSession::open(HostConfig {
        identity: IdentityConfig::GenerateEphemeral,
        persistence: PersistenceConfig::Ephemeral,
        role: HostRole::Endpoint,
        destinations: vec![
            DestinationConfig::Single(
                prns_groups_reticulum::destination_config(sync_limits).unwrap(),
            ),
            DestinationConfig::Single(enrollment::destination_config(enrollment_limits).unwrap()),
        ],
        required_capabilities: vec![],
        limits: PrnsLimits::balanced(),
    })
    .await
    .unwrap();
    let identity = host.client().identity_hash().unwrap();
    let (admit, mut admitted) = mpsc::unbounded_channel();
    let client = Client::new(std::sync::Arc::new(DeferredOwner(
        admit,
        crate::InputBudget::default(),
    )));
    let (_failed_sync_sender, failed_sync) = mpsc::channel(1);
    let (_failed_enroll_sender, failed_enroll) = mpsc::channel(1);
    let (_failed_stop, failed_stopped) = watch::channel(false);
    let refused = run(
        HubConfig {
            client: client.clone(),
            host: HubHost::Shared(host.client()),
            sync: HubDestination {
                destination: prns_groups_reticulum::destination_for(identity).unwrap(),
                jobs: failed_sync,
            },
            enrollment: HubDestination {
                destination: enrollment::destination_for(identity).unwrap(),
                jobs: failed_enroll,
            },
            limits: sync_limits,
            enrollment_limits,
            policy: SyncPolicy::default(),
            announcements: HubAnnouncements::Policy,
        },
        failed_stopped,
    );
    let reject_support = async {
        let job = admitted.recv().await.unwrap();
        assert!(matches!(
            job.command,
            crate::client::Command::ProfileSupport(_)
        ));
        job.fail(Error::Enrollment(
            crate::enrollment::EnrollmentError::UnsupportedProfile,
        ));
    };
    let (refused, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(refused, reject_support)
    })
    .await
    .unwrap();
    assert!(matches!(
        refused,
        Err(Error::Enrollment(
            crate::enrollment::EnrollmentError::UnsupportedProfile
        ))
    ));
    assert!(matches!(
        admitted.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let (_sync_sender, sync_jobs) = mpsc::channel(1);
    let (_enroll_sender, enroll_jobs) = mpsc::channel(1);
    let (stop, stopped) = watch::channel(false);
    let runner = run(
        HubConfig {
            client,
            host: HubHost::Shared(host.client()),
            sync: HubDestination {
                destination: prns_groups_reticulum::destination_for(identity).unwrap(),
                jobs: sync_jobs,
            },
            enrollment: HubDestination {
                destination: enrollment::destination_for(identity).unwrap(),
                jobs: enroll_jobs,
            },
            limits: sync_limits,
            enrollment_limits,
            policy: SyncPolicy::default(),
            announcements: HubAnnouncements::Policy,
        },
        stopped,
    );
    let controller = async {
        let saturated = tokio::time::timeout(Duration::from_secs(2), admitted.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            saturated.command,
            crate::client::Command::ProfileSupport(_)
        ));
        saturated.fail(Error::Busy);
        let support_job = tokio::time::timeout(Duration::from_secs(4), admitted.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            support_job.command,
            crate::client::Command::ProfileSupport(_)
        ));
        let _ = support_job.reply.send(Ok(crate::client::Reply::Done));
        let identity_busy = tokio::time::timeout(Duration::from_secs(2), admitted.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            identity_busy.command,
            crate::client::Command::Identity
        ));
        identity_busy.fail(Error::Busy);
        let identity_job = tokio::time::timeout(Duration::from_secs(4), admitted.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            identity_job.command,
            crate::client::Command::Identity
        ));
        let _ = identity_job
            .reply
            .send(Ok(crate::client::Reply::Identity(identity)));
        let job = tokio::time::timeout(Duration::from_secs(2), admitted.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(job.command, crate::client::Command::Maintain(_)));
        stop.send(true).unwrap();
        job
    };
    let (result, admitted_job) = tokio::time::timeout(Duration::from_secs(7), async {
        tokio::join!(runner, controller)
    })
    .await
    .expect("stop does not wait for the blocked database owner");
    result.unwrap();
    assert!(admitted_job.reply.is_closed());
    // The owner still holds the admitted job and chooses its terminal result.
    admitted_job.fail(Error::Unavailable);
    assert!(host.client().snapshot().await.unwrap().runtime.running);
    host.stop().await.unwrap();
}
