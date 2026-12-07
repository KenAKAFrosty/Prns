//! What resumes when a host starts, and what local data keeps while no host
//! runs.
use super::*;
use prns_groups::{GroupSyncProgress, PeerCoverage, RunnerState};
use prns_groups_core::GroupId;
use prns_identities::api::Command;
use std::time::{Duration, Instant};

fn enable(
    catalog: &prns_identities::api::IdentityCatalogClient,
    identity: &prns_identities::api::IdentityClient,
) {
    assert_matches!(
        wait(support::transition(
            catalog,
            identity,
            core::TransitionTarget::Enable
        )),
        core::OperationResult::Enabled { .. }
    );
}

#[test]
fn startup_recovery_resumes_current_identities_only_when_selected() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let catalog = runtime.identities().unwrap();
    let enabled = wait(support::configured(&catalog, 31, None));
    enable(&catalog, &enabled);
    let before = wait(support::running(&enabled));
    let paused = wait(support::configured(&catalog, 32, None));
    let reserved = wait(support::configured(&catalog, 33, None));
    let prepared = wait(reserved.prepare(core::TransitionTarget::Enable)).unwrap();
    let token = wait(catalog.reserve(prepared.clone(), core::CommandDigest([33; 32]))).unwrap();
    let references = [
        enabled.reference(),
        paused.reference(),
        reserved.reference(),
    ];
    close(&runtime);

    let dormant = ready(&root, OpenMode::OpenExisting, options());
    let catalog = dormant.identities().unwrap();
    let snapshot = wait(catalog.identity(references[0]).unwrap().snapshot()).unwrap();
    assert_eq!(snapshot.identity, before.identity);
    assert_eq!(snapshot.runtime, core::RuntimeStatus::Unavailable);
    close(&dormant);

    let restored = ready(&root, OpenMode::OpenExisting, recovering());
    let catalog = restored.identities().unwrap();
    let after = wait(support::running(&catalog.identity(references[0]).unwrap()));
    assert_eq!(after.identity, before.identity);
    for reference in &references[1..] {
        let snapshot = wait(catalog.identity(*reference).unwrap().snapshot()).unwrap();
        assert_eq!(snapshot.identity.desired, core::DesiredState::Paused);
        assert_eq!(snapshot.identity.pending, None);
        assert_eq!(snapshot.runtime, core::RuntimeStatus::Unavailable);
    }
    // Recovery leaves a reservation that never began alone.
    assert_eq!(
        wait(catalog.operation(token, Command::Transition(prepared))).unwrap(),
        core::OperationState::Reserved
    );
    close(&restored);
}

#[test]
fn recovery_does_not_hide_an_activation_failure() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::configured(&catalog, 51, None));
    enable(&catalog, &identity);
    let before = wait(support::running(&identity));
    let reference = identity.reference();
    close(&runtime);

    let mut starved = recovering();
    starved.identity_budget.capacity.held_keys = 0;
    let reopened = ready(&root, OpenMode::OpenExisting, starved);
    let identity = reopened.identities().unwrap().identity(reference).unwrap();
    let failed = wait(support::settle(&identity, |snapshot| {
        snapshot.last_error.is_some()
    }));
    assert_eq!(failed.identity, before.identity);
    assert_eq!(failed.runtime, core::RuntimeStatus::Unavailable);
    let status = reopened.status();
    assert_matches!(status.local, LocalStatus::Ready);
    assert_matches!(status.network, NetworkStatus::Ready { .. });
    let diagnostic = status.latest_identity_diagnostic.unwrap();
    assert_eq!(diagnostic.identity, Some(reference));
    assert_eq!(Some(diagnostic.api_error()), failed.last_error);
    close(&reopened);
}

#[test]
fn a_stopped_network_keeps_local_clients_and_the_enabled_intent() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, recovering());
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::configured(&catalog, 61, None));
    enable(&catalog, &identity);
    let before = wait(support::running(&identity));
    let groups = runtime.groups(identity.reference()).unwrap();
    let group = wait(journey::create(&groups, "Kept offline"));
    let host = runtime.host().unwrap();
    let first = wait(runtime.network_ready()).unwrap();

    let stopped = runtime.stop_networking().unwrap();
    // Dropping one handle of the change cancels nothing.
    drop(stopped.clone());
    assert_matches!(wait(stopped.wait()), Ok(()));
    let status = runtime.status();
    assert_matches!(status.local, LocalStatus::Ready);
    assert_matches!(status.network, NetworkStatus::Offline);
    assert_eq!(host.identity_hash(), Err(SessionError::Stopped));
    let offline = wait(identity.snapshot()).unwrap();
    assert_eq!(offline.identity, before.identity);
    assert_eq!(offline.runtime, core::RuntimeStatus::Unavailable);
    assert_eq!(wait(catalog.identities()).unwrap().len(), 1);
    assert_eq!(
        wait(groups.conversation(group, support::QUERY_PAGE))
            .unwrap()
            .title,
        "Kept offline"
    );
    assert_eq!(
        wait(groups.conversations(None, support::QUERY_PAGE))
            .unwrap()
            .items
            .len(),
        1
    );
    // Stopping the host does not release the directory.
    let competing = open(
        &root,
        OpenMode::OpenExisting,
        Networking::Offline,
        options(),
    );
    assert_matches!(
        wait(competing.ready()),
        Err(LocalUnavailable::Failed(cause)) if matches!(
            &*cause,
            OpenError::Catalog(CatalogError::Identity(prns_identities::owned::Error::Store(prns_identities::Error::Busy)))
        )
    );
    assert_matches!(wait(competing.close().wait()), Ok(()));

    let restarted = runtime
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert!(restarted.generation() > first);
    assert_matches!(wait(restarted.wait()), Ok(()));
    assert_eq!(wait(support::running(&identity)).identity, before.identity);
    close(&runtime);

    let reopened = ready(&root, OpenMode::OpenExisting, recovering());
    let records = wait(reopened.identities().unwrap().identities()).unwrap();
    assert_eq!(records, vec![before.identity]);
    close(&reopened);
}

/// Group progress has no change notification, so this polls with a deadline.
fn progress(
    client: &prns_groups::Client,
    group: GroupId,
    settled: impl Fn(&GroupSyncProgress) -> bool,
) -> GroupSyncProgress {
    let deadline = Instant::now() + WAIT;
    loop {
        let value = client.synchronization_progress(group);
        if settled(&value) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "progress did not settle: {value:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn running(value: &GroupSyncProgress) -> bool {
    value.runner == RunnerState::Running
}

#[test]
fn group_sync_progress_follows_only_its_identity_runner() {
    let idle = GroupSyncProgress {
        runner: RunnerState::Stopped,
        coverage: PeerCoverage::Partial,
        control: None,
        peers: vec![],
    };
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, recovering());
    let catalog = runtime.identities().unwrap();
    let first = wait(support::configured(&catalog, 71, None));
    let second = wait(support::configured(&catalog, 72, None));
    let first_client = runtime.groups(first.reference()).unwrap();
    let second_client = runtime.groups(second.reference()).unwrap();
    let unknown = GroupId([71; 32]);
    assert_eq!(first_client.synchronization_progress(unknown), idle);
    assert_eq!(second_client.synchronization_progress(unknown), idle);
    let mut stale = first.reference();
    stale.id.incarnation[0] ^= 1;
    let stale_client = runtime.groups(stale).unwrap();

    enable(&catalog, &first);
    progress(&first_client, unknown, running);
    assert_eq!(second_client.synchronization_progress(unknown), idle);
    assert_eq!(stale_client.synchronization_progress(unknown), idle);
    // Another client of the same identity sees the same runner.
    assert!(running(
        &runtime
            .groups(first.reference())
            .unwrap()
            .synchronization_progress(unknown)
    ));
    let group = wait(journey::create(&first_client, "Observed"));
    let detail = wait(first_client.conversation(group, support::QUERY_PAGE)).unwrap();
    let observed = progress(&first_client, group, |value| value.control.is_some());
    assert_eq!(
        observed,
        GroupSyncProgress {
            runner: RunnerState::Running,
            coverage: PeerCoverage::Complete,
            control: Some(detail.control),
            peers: vec![],
        }
    );

    enable(&catalog, &second);
    progress(&second_client, unknown, running);
    assert_matches!(
        wait(support::transition(
            &catalog,
            &first,
            core::TransitionTarget::Pause
        )),
        core::OperationResult::Paused { .. }
    );
    progress(&first_client, group, |value| !running(value));
    assert!(running(&second_client.synchronization_progress(unknown)));
    enable(&catalog, &first);
    progress(&first_client, group, |value| {
        running(value) && value.control.is_some()
    });

    assert_matches!(wait(runtime.stop_networking().unwrap().wait()), Ok(()));
    assert_eq!(
        first_client.synchronization_progress(group).runner,
        RunnerState::Stopped
    );
    assert_eq!(second_client.synchronization_progress(unknown), idle);
    let restarted = runtime
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert_matches!(wait(restarted.wait()), Ok(()));
    progress(&first_client, group, |value| {
        running(value) && value.control.is_some()
    });
    progress(&second_client, unknown, running);
    close(&runtime);
    assert_eq!(
        first_client.synchronization_progress(group).runner,
        RunnerState::Stopped
    );

    let reopened = ready(&root, OpenMode::OpenExisting, recovering());
    let replacement = reopened.groups(first.reference()).unwrap();
    progress(&replacement, group, |value| {
        running(value) && value.control.is_some()
    });
    // A client of the closed runtime never sees the new one.
    assert_eq!(
        first_client.synchronization_progress(group).runner,
        RunnerState::Stopped
    );
    assert_eq!(second_client.synchronization_progress(unknown), idle);
    close(&reopened);
    assert_eq!(
        replacement.synchronization_progress(group).runner,
        RunnerState::Stopped
    );
}
