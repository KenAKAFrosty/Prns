//! Local data: the checked options, the group stores and the settings kept
//! beside the identity catalog.
use super::*;
use prns_groups as groups;
use prns_groups::Clock;
use prns_identities::announces::{Interval, ManualRequest, Millis, Settings};
use prns_service_runtime::{AnnouncePolicy, InvalidOptions};
use std::time::Duration;

fn refused(root: &Root, networking: Networking, options: RuntimeOptions) -> OpenError {
    let error = match ServiceRuntime::open(root.path(), OpenMode::CreateNew, networking, options) {
        Ok(_) => panic!("the runtime opened"),
        Err(error) => error,
    };
    assert!(!root.path().exists());
    error
}

fn invalid(options: RuntimeOptions) -> InvalidOptions {
    match refused(&Root::new(), Networking::Offline, options) {
        OpenError::InvalidOptions(invalid) => invalid,
        other => panic!("{other:?}"),
    }
}

#[test]
fn invalid_options_are_refused_before_the_directory_is_made() {
    let mut queue = options();
    queue.queue_capacity = std::num::NonZeroUsize::new(1 << 20).unwrap();
    assert_matches!(invalid(queue), InvalidOptions::Identities);

    let mut cache = options();
    cache.cache_bytes_per_identity = 1 << 19;
    assert_matches!(invalid(cache), InvalidOptions::Caches);
    let mut total = options();
    total.total_cache_bytes = 3 << 20;
    assert_matches!(invalid(total), InvalidOptions::Caches);

    let mut retention = options();
    retention.retention.max_operations = 0;
    assert_matches!(
        invalid(retention),
        InvalidOptions::Groups(groups::Error::InvalidInput)
    );
    for catalog in [
        groups::enrollment::CatalogLimits {
            max_groups: Some(0),
            ..Default::default()
        },
        groups::enrollment::CatalogLimits {
            max_maintenance_rows: 0,
            ..Default::default()
        },
        groups::enrollment::CatalogLimits {
            max_catalog_bytes: 1024,
            ..Default::default()
        },
    ] {
        let mut limits = options();
        limits.catalog = catalog;
        assert_matches!(
            invalid(limits),
            InvalidOptions::Groups(groups::Error::Enrollment(
                groups::enrollment::EnrollmentError::Invalid
            ))
        );
    }

    // The group service's error is opaque; its debug form names the cause.
    let mut operations = options();
    operations.carrier.operations = 0;
    let mut links = options();
    links.carrier.outgoing_links = 0;
    for carrier in [operations, links] {
        assert_matches!(
            invalid(carrier),
            InvalidOptions::Carrier(error)
                if format!("{error:?}") == "GroupServiceError(Network(Scope(InvalidLimits)))"
        );
    }
    let mut client = options();
    client.group_client.max_pending_job_bytes = 0;
    assert_matches!(
        invalid(client),
        InvalidOptions::Carrier(error) if format!("{error:?}") == "GroupServiceError(InvalidOptions)"
    );
    // The client must also accept the largest job the carrier hands it,
    // which is more than the payload alone.
    let mut payload = options();
    let bytes = payload.carrier.enrollment.max_frame_bytes as u64;
    payload.group_client = groups::ClientLimits {
        max_job_bytes: bytes,
        max_pending_job_bytes: bytes * 2,
    };
    assert_matches!(
        invalid(payload),
        InvalidOptions::Carrier(error) if format!("{error:?}") == "GroupServiceError(InvalidOptions)"
    );

    for period in [
        Duration::from_secs(1),
        Duration::from_secs(367 * 24 * 60 * 60),
    ] {
        let mut announce = options();
        announce.announce = AnnouncePolicy::Every(period);
        assert_matches!(invalid(announce), InvalidOptions::AnnounceInterval);
    }

    let callback = HostEmbedding {
        application_events: prns_host_runtime::ApplicationEventDispatch::EmbeddingCallback,
        ..HostEmbedding::default()
    };
    assert_matches!(
        refused(&Root::new(), Networking::Start(start(callback)), options()),
        OpenError::Networking(StartNetworkingError::EmbeddingCallbackMissing)
    );
}

/// The identity stores in the runtime's directory.
fn stores(root: &Root) -> usize {
    std::fs::read_dir(root.path().join("domains"))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_file())
        .count()
}

fn context() -> groups::ExecutionContext {
    groups::ExecutionContext {
        clock: groups::SystemClock.now(),
    }
}

fn create_group(profile: groups::GroupProfile) -> groups::Intent {
    groups::Intent::Create {
        profile,
        title: "Carrier support".into(),
    }
}

#[test]
fn group_storage_exists_only_for_configured_identities() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::create(&catalog, 1, None));
    let reference = identity.reference();
    assert_matches!(
        wait(
            runtime
                .groups(reference)
                .unwrap()
                .conversations(None, support::QUERY_PAGE)
        ),
        Err(groups::ApiError::Unavailable)
    );
    let mut unknown = reference;
    unknown.id.incarnation[0] ^= 1;
    assert_matches!(
        wait(
            runtime
                .groups(unknown)
                .unwrap()
                .conversations(None, support::QUERY_PAGE)
        ),
        Err(groups::ApiError::Unavailable)
    );
    assert_eq!(stores(&root), 0);
    assert_matches!(
        wait(support::transition(
            &catalog,
            &identity,
            core::TransitionTarget::AddService(support::GROUP_SERVICE)
        )),
        core::OperationResult::ServiceAdded {
            service: support::GROUP_SERVICE,
            ..
        }
    );
    assert_eq!(stores(&root), 1);
    let client = runtime.groups(reference).unwrap();
    let page = wait(client.conversations(None, support::QUERY_PAGE)).unwrap();
    assert!(page.items.is_empty() && page.next.is_none());

    // Without a host the identity cannot activate. Group work that needs it
    // is refused and leaves no retained intent.
    assert_matches!(wait(runtime.stop_networking().unwrap().wait()), Ok(()));
    let request = groups::create_request_id().unwrap();
    assert_matches!(
        wait(client.submit(request, create_group(Default::default()), context())),
        Err(groups::ApiError::Unavailable)
    );
    assert_matches!(wait(client.operation(request)), Ok(None));
    close(&runtime);
}

/// The identity runtime holds its effects while no host is attached, so a
/// lifecycle change made offline waits for the next host and then finishes.
#[test]
fn an_identity_change_made_offline_finishes_when_a_host_starts() {
    let root = Root::new();
    let runtime = open(&root, OpenMode::CreateNew, Networking::Offline, options());
    wait(runtime.ready()).unwrap();
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::create(&catalog, 3, None));
    let prepared =
        wait(identity.prepare(core::TransitionTarget::AddService(support::GROUP_SERVICE))).unwrap();
    let token = wait(catalog.reserve(prepared.clone(), core::CommandDigest([3; 32]))).unwrap();
    assert_eq!(
        wait(identity.begin(token, prepared.clone())),
        Ok(core::OperationState::Transitioning)
    );
    let command = prns_identities::api::Command::Transition(prepared);
    assert_eq!(
        wait(catalog.operation(token, command.clone())),
        Ok(core::OperationState::Transitioning)
    );
    assert_eq!(stores(&root), 0);
    let started = runtime
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert_matches!(wait(started.wait()), Ok(()));
    // The catalog has no completion notification, so this polls with a
    // deadline.
    let deadline = std::time::Instant::now() + WAIT;
    let finished = loop {
        match wait(catalog.operation(token, command.clone())).unwrap() {
            core::OperationState::Completed(result) => break result,
            state => {
                assert!(std::time::Instant::now() < deadline, "{state:?}");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };
    assert_matches!(
        finished,
        core::OperationResult::ServiceAdded {
            service: support::GROUP_SERVICE,
            ..
        }
    );
    assert_eq!(stores(&root), 1);
    close(&runtime);
}

#[test]
fn the_identity_diagnostic_is_historical() {
    let root = Root::new();
    let runtime = open(&root, OpenMode::CreateNew, Networking::Offline, options());
    wait(runtime.ready()).unwrap();
    assert!(runtime.status().latest_identity_diagnostic.is_none());
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::create(&catalog, 2, None));
    let mut stale = wait(identity.snapshot()).unwrap().identity.metadata_guard();
    stale.metadata_revision += 1;
    let rejected =
        wait(identity.update_metadata(stale, core::Metadata::new("unchanged", None).unwrap()))
            .unwrap_err();
    let diagnostic = runtime.status().latest_identity_diagnostic.unwrap();
    assert_eq!(diagnostic.identity, Some(identity.reference()));
    assert_eq!(diagnostic.api_error(), rejected);
    assert_matches!(runtime.status().local, LocalStatus::Ready);
    close(&runtime);
    let kept = runtime.status().latest_identity_diagnostic.unwrap();
    assert_eq!(kept.identity, diagnostic.identity);
    assert!(Arc::ptr_eq(&kept.error, &diagnostic.error));
}

#[test]
fn carrier_capabilities_reject_unsupported_profiles_and_a_narrow_reopen_fails() {
    let profile = groups::GroupProfile::default();
    let root = Root::new();
    // The carrier wraps each envelope, so a frame of exactly the profile's
    // wire bound cannot carry that bound.
    let mut narrow = options();
    narrow.carrier.sync.max_frame_bytes = profile.max_wire_bytes as usize;
    let runtime = ready(&root, OpenMode::CreateNew, narrow);
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::configured(&catalog, 51, None));
    let reference = identity.reference();
    assert_matches!(
        wait(support::transition(
            &catalog,
            &identity,
            core::TransitionTarget::Enable
        )),
        core::OperationResult::Enabled { .. }
    );
    wait(support::running(&identity));
    let client = runtime.groups(reference).unwrap();
    let rejected = groups::create_request_id().unwrap();
    let request = |id| groups::Request {
        id,
        intent: create_group(profile),
        original_scope: None,
    };
    assert_eq!(
        wait(client.execute(request(rejected), context())),
        Err(groups::ApiError::Rejected {
            reason: prns_groups_core::RejectionReason::UnsupportedProfile,
        })
    );
    assert_eq!(
        wait(client.operation(rejected)).unwrap().unwrap().state,
        groups::retained::State::Rejected(prns_groups_core::RejectionReason::UnsupportedProfile)
    );
    let page = wait(client.conversations(None, support::QUERY_PAGE)).unwrap();
    assert!(page.items.is_empty() && page.next.is_none());
    close(&runtime);

    let broad = ready(&root, OpenMode::OpenExisting, recovering());
    let identity = broad.identities().unwrap().identity(reference).unwrap();
    wait(support::running(&identity));
    let client = broad.groups(reference).unwrap();
    assert_matches!(
        wait(client.execute(request(groups::create_request_id().unwrap()), context())),
        Ok(groups::Outcome::Created(_))
    );
    close(&broad);

    let mut narrow = recovering();
    narrow.carrier.enrollment.max_frame_bytes = profile.max_enrollment_frame_bytes as usize - 1;
    let failed = open(&root, OpenMode::OpenExisting, online(), narrow);
    assert_matches!(wait(failed.ready()), Err(LocalUnavailable::Failed(_)));
    assert_matches!(wait(failed.close().wait()), Ok(()));

    let restored = open(
        &root,
        OpenMode::OpenExisting,
        Networking::Offline,
        options(),
    );
    wait(restored.ready()).unwrap();
    let page = wait(
        restored
            .groups(reference)
            .unwrap()
            .conversations(None, support::QUERY_PAGE),
    )
    .unwrap();
    assert_eq!((page.items.len(), page.next.is_none()), (1, true));
    close(&restored);
}

/// `prepare` reports what the last group write left, even when the group
/// dependencies take several storage worker turns to read again.
#[test]
fn prepare_right_after_a_group_write_reports_it() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::configured(&catalog, 52, None));
    assert_matches!(
        wait(support::transition(
            &catalog,
            &identity,
            core::TransitionTarget::Enable
        )),
        core::OperationResult::Enabled { .. }
    );
    wait(support::running(&identity));
    let client = runtime.groups(identity.reference()).unwrap();
    // Past four groups, one turn no longer reads every group.
    for created in 1..=12 {
        let request = groups::Request {
            id: groups::create_request_id().unwrap(),
            intent: create_group(groups::GroupProfile::default()),
            original_scope: None,
        };
        assert_matches!(
            wait(client.execute(request, context())),
            Ok(groups::Outcome::Created(_))
        );
        let prepared = wait(identity.prepare(core::TransitionTarget::Pause)).unwrap();
        assert_eq!(prepared.review.entries[0].unwrap().authority_count, created);
    }
    close(&runtime);
}

#[test]
fn announcement_settings_stay_local_and_persist_across_reopen() {
    let manual = Settings {
        interval: Interval::Manual,
    };
    let every = Settings {
        interval: Interval::Every(Millis::new(900_000)),
    };
    let root = Root::new();
    let runtime = open(&root, OpenMode::CreateNew, Networking::Offline, options());
    wait(runtime.ready()).unwrap();
    let catalog = runtime.identities().unwrap();
    let first = wait(support::create(&catalog, 21, None)).reference();
    let second = wait(support::create(&catalog, 22, None)).reference();
    let first_control = runtime.announcements(first).unwrap();
    let second_control = runtime.announcements(second).unwrap();
    assert_eq!(wait(first_control.settings()), Ok(manual));
    assert_eq!(wait(first_control.set_settings(every)), Ok(every));
    assert_eq!(wait(second_control.set_settings(manual)), Ok(manual));
    assert_eq!(
        wait(first_control.set_settings(Settings {
            interval: Interval::Every(Millis::new(1_000)),
        })),
        Err(core::ApiError::InvalidInput)
    );
    // Nothing announces while the identity is not online.
    assert_eq!(wait(first_control.announce()), Ok(ManualRequest::Disabled));
    let mut foreign = first;
    foreign.public_hash = core::IdentityHash::new([0; 16]);
    assert_matches!(
        wait(runtime.announcements(foreign).unwrap().settings()),
        Err(core::ApiError::Authority {
            reason: core::Fault::IdentityChanged
        })
    );
    close(&runtime);
    assert_matches!(
        wait(first_control.settings()),
        Err(core::ApiError::Submission {
            reason: core::SubmissionFailure::Closed
        })
    );

    let reopened = open(
        &root,
        OpenMode::OpenExisting,
        Networking::Offline,
        options(),
    );
    wait(reopened.ready()).unwrap();
    assert_eq!(
        wait(reopened.announcements(first).unwrap().settings()),
        Ok(every)
    );
    assert_eq!(
        wait(reopened.announcements(second).unwrap().settings()),
        Ok(manual)
    );
    assert_eq!(
        wait(reopened.announcements(first).unwrap().announce()),
        Ok(ManualRequest::Disabled)
    );
    close(&reopened);
}

#[test]
fn a_damaged_group_store_is_reported_and_not_reinitialized() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let catalog = runtime.identities().unwrap();
    wait(support::configured(&catalog, 94, None));
    close(&runtime);
    drop(runtime);

    let path = std::fs::read_dir(root.path().join("domains"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| entry.file_type().unwrap().is_file())
        .unwrap()
        .path();
    // Remove one required table but keep the identity binding. Opening must
    // report the partial store, never initialize it again.
    let table: redb::TableDefinition<u8, &[u8]> =
        redb::TableDefinition::new("prns_group_enrollment_v1");
    {
        let database = redb::Database::open(&path).unwrap();
        let write = database.begin_write().unwrap();
        assert!(write.delete_table(table).unwrap());
        write.commit().unwrap();
    }

    let reopened = open(
        &root,
        OpenMode::OpenExisting,
        Networking::Offline,
        options(),
    );
    let failure = match wait(reopened.ready()) {
        Err(LocalUnavailable::Failed(cause)) => cause,
        other => panic!("{other:?}"),
    };
    let OpenError::Catalog(CatalogError::Identity(prns_identities::owned::Error::Driver(error))) =
        &*failure
    else {
        panic!("{failure:?}");
    };
    assert_eq!(
        format!("{error:?}"),
        "GroupServiceError(Local(Schema(Group(Enrollment(MissingCatalog)))))"
    );
    assert_eq!(
        error.service_failure(),
        core::ServiceFailure::StorageUnavailable
    );
    assert_matches!(wait(reopened.close().wait()), Ok(()));
    drop(reopened);
    let database = redb::Database::open(&path).unwrap();
    let read = redb::ReadableDatabase::begin_read(&database).unwrap();
    assert_matches!(
        read.open_table(table),
        Err(redb::TableError::TableDoesNotExist(_))
    );
    assert!(root.path().join("identities").exists());
}
