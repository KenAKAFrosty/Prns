//! Creating, opening, stopping and closing the installation.
use crate::support::{disabled_profiles, generation, local, no_profiles, wait, Root};
use prns_chat_app::bootstrap::{AppBootstrapError, Registry};
use prns_host_runtime::HostEmbedding;
use prns_service_runtime_uniffi::{
    identities::KeyError,
    identity::{
        api::{Command, CreateKey, CreateRequestId},
        keys::KeyOwner,
        Error as KeyFailure,
    },
    identity_core as core, ServiceLocalStatus,
};
use prns_storage::files;
use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    },
    task::{Context, Waker},
    time::{Duration, Instant},
};

#[test]
fn concurrent_starts_and_a_reload_share_one_runtime_that_reopens_with_the_same_keys() {
    let root = Root::new();
    let registry = Arc::new(Registry::with_initial_connections(no_profiles));
    let operations = registry.remote_control_operations().unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            let path = root.0.clone();
            std::thread::spawn(move || {
                barrier.wait();
                registry.start_new(path, HostEmbedding::default())
            })
        })
        .collect();
    let results: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    let owner = registry.owner().unwrap();
    for result in results {
        match result {
            Ok(candidate) => assert!(Arc::ptr_eq(&candidate, &owner)),
            Err(AppBootstrapError::StartInProgress) => {}
            Err(error) => panic!("unexpected concurrent start: {error}"),
        }
    }
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    assert!(wait(owner.identities().unwrap().identities())
        .unwrap()
        .is_empty());
    let expected = root.controller_hash();
    let target = root.target_hash();
    assert_ne!(expected, target);
    use prns_service_runtime_uniffi::host::remote_control::{
        remote_control_controller_identity_hash, RemoteControlControllerIdentitySettlement,
    };
    let RemoteControlControllerIdentitySettlement::Completed { value } =
        wait(owner.host().unwrap().remote_control_controller_identity()).unwrap()
    else {
        panic!("the Remote Control service is unavailable")
    };
    assert_eq!(
        remote_control_controller_identity_hash(value)
            .unwrap()
            .value,
        expected.as_bytes()
    );
    assert_eq!(
        owner.host().unwrap().identity_hash().unwrap().as_slice(),
        expected.as_bytes()
    );
    assert!(matches!(
        KeyOwner::open_existing(root.controller(), expected),
        Err(KeyFailure::Busy)
    ));
    assert!(matches!(
        KeyOwner::open_existing(root.target(), target),
        Err(KeyFailure::Busy)
    ));
    // Releasing a handle the UI borrowed does not close the runtime.
    drop(owner);
    let owner = registry.owner().unwrap();
    assert_eq!(local(&owner), ServiceLocalStatus::Ready);
    let duplicate = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    assert!(Arc::ptr_eq(&duplicate, &owner));
    let other = Root::new();
    assert!(matches!(
        registry.start_new(&other.0, HostEmbedding::default()),
        Err(AppBootstrapError::DifferentInstallation)
    ));
    assert!(!other.installation().exists());
    let borrowed = owner.identities().unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert!(wait(borrowed.identities()).is_err());
    assert_eq!(local(&owner), ServiceLocalStatus::Closed);
    drop(KeyOwner::open_existing(root.controller(), expected).unwrap());
    drop(KeyOwner::open_existing(root.target(), target).unwrap());
    let reopened = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    assert!(!Arc::ptr_eq(&reopened, &owner));
    assert!(Arc::ptr_eq(
        &operations,
        &registry.remote_control_operations().unwrap()
    ));
    wait(reopened.ready()).unwrap();
    wait(reopened.network_ready()).unwrap();
    assert_eq!(
        reopened.host().unwrap().identity_hash().unwrap().as_slice(),
        expected.as_bytes()
    );
    assert!(wait(reopened.identities().unwrap().identities())
        .unwrap()
        .is_empty());
    assert_eq!(root.target_hash(), target);
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn opening_never_repairs_a_wrong_marker_or_a_missing_key() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry.prepare_new(&root.0).unwrap();
    wait(owner.ready()).unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    let expected = root.controller_hash();
    let marker_path = root.marker();
    let original = std::fs::read(&marker_path).unwrap();
    let open = || registry.open_existing(&root.0, HostEmbedding::default());

    let mut marker = original.clone();
    marker[8..12].copy_from_slice(&4_u32.to_le_bytes());
    std::fs::write(&marker_path, &marker).unwrap();
    assert!(matches!(
        open(),
        Err(AppBootstrapError::UnsupportedInstallation { version: 4 })
    ));
    assert_eq!(std::fs::read(&marker_path).unwrap(), marker);

    marker = original.clone();
    marker.push(0);
    std::fs::write(&marker_path, &marker).unwrap();
    assert!(matches!(
        open(),
        Err(AppBootstrapError::MarkerWrongLength { length: 45 })
    ));

    marker = original.clone();
    marker[..8].copy_from_slice(b"OTHERAPP");
    std::fs::write(&marker_path, &marker).unwrap();
    assert!(matches!(open(), Err(AppBootstrapError::MarkerUnrecognized)));

    marker = original.clone();
    marker[12] ^= 1;
    std::fs::write(&marker_path, &marker).unwrap();
    assert!(matches!(
        open(),
        Err(AppBootstrapError::ControllerKey {
            error: KeyError::IdentityMismatch
        })
    ));
    assert_eq!(
        KeyOwner::open_existing(root.controller(), expected)
            .unwrap()
            .identity_hash(),
        expected
    );

    marker = original.clone();
    marker[28] ^= 1;
    std::fs::write(&marker_path, &marker).unwrap();
    assert!(matches!(
        open(),
        Err(AppBootstrapError::ManagementTargetKey {
            error: KeyError::IdentityMismatch
        })
    ));
    assert_eq!(std::fs::read(&marker_path).unwrap(), marker);

    std::fs::write(&marker_path, &original).unwrap();
    let target_path = root.target().join("identity.key");
    let target_key = std::fs::read(&target_path).unwrap();
    std::fs::remove_file(&target_path).unwrap();
    assert!(matches!(
        open(),
        Err(AppBootstrapError::ManagementTargetKey {
            error: KeyError::Missing
        })
    ));
    assert!(!target_path.exists(), "opening made a new target key");
    std::fs::write(&target_path, &target_key).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let key_path = root.controller().join("identity.key");
    std::fs::remove_file(&key_path).unwrap();
    assert!(matches!(
        open(),
        Err(AppBootstrapError::ControllerKey {
            error: KeyError::Missing
        })
    ));
    assert!(!key_path.exists(), "opening made a new controller key");
    assert_eq!(std::fs::read(&marker_path).unwrap(), original);
    assert!(matches!(
        registry.start_new(&root.0, HostEmbedding::default()),
        Err(AppBootstrapError::InstallationExists)
    ));
    assert!(!key_path.exists(), "a create replaced the installation");

    std::fs::remove_file(&marker_path).unwrap();
    assert!(matches!(open(), Err(AppBootstrapError::MissingMarker)));
    files::create_private_directory(&marker_path).unwrap();
    assert!(matches!(open(), Err(AppBootstrapError::MarkerNotAFile)));
}

#[test]
fn an_alpha_installation_is_reported_by_its_version_and_can_be_reset() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry.prepare_new(&root.0).unwrap();
    wait(owner.ready()).unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    let mut marker = std::fs::read(root.marker()).unwrap();
    marker[8..12].copy_from_slice(&2_u32.to_le_bytes());
    std::fs::write(root.marker(), &marker).unwrap();

    let fresh = Registry::with_initial_connections(no_profiles);
    assert!(matches!(
        fresh.prepare_existing(&root.0),
        Err(AppBootstrapError::UnsupportedInstallation { version: 2 })
    ));
    wait(fresh.reset(fresh.prepare_reset().unwrap())).unwrap();
    assert!(!root.installation().exists());
    let created = fresh.prepare_new(&root.0).unwrap();
    wait(created.ready()).unwrap();
    wait(fresh.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_failed_creation_leaves_no_installation_and_can_be_repeated() {
    use std::sync::Mutex;
    static PATH: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
    fn obstruct_the_catalog(
    ) -> Result<Vec<prns_host_runtime::connections::Profile>, prns_host_runtime::connections::Error>
    {
        // The profiles are chosen after the keys exist and before the runtime
        // creates its catalog. A file in the catalog's place makes that fail.
        let staging = PATH.lock().unwrap().clone().unwrap();
        std::fs::write(staging.join("identities"), b"in the way").unwrap();
        Ok(vec![])
    }
    let root = Root::new();
    *PATH.lock().unwrap() = Some(root.staging());
    let failing = Registry::with_initial_connections(obstruct_the_catalog);
    assert!(matches!(
        failing.prepare_new(&root.0),
        Err(AppBootstrapError::Runtime { .. })
    ));
    assert!(!root.installation().exists());
    assert!(!root.staging().exists());
    assert!(matches!(
        failing.owner(),
        Err(AppBootstrapError::NotStarted)
    ));

    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry.prepare_new(&root.0).unwrap();
    wait(owner.ready()).unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert!(root.marker().exists());
}

#[test]
fn an_interrupted_creation_is_replaced_by_the_next_one() {
    let root = Root::new();
    // What a crash during creation leaves: a staging directory with keys and
    // no marker. The platform sees no installation.
    files::create_private_directory(&root.staging()).unwrap();
    let key = KeyOwner::create_new(root.staging().join("controller")).unwrap();
    let interrupted = key.identity_hash();
    drop(key);
    let registry = Registry::with_initial_connections(no_profiles);
    assert!(matches!(
        registry.prepare_existing(&root.0),
        Err(AppBootstrapError::Files { .. })
    ));
    assert!(root.staging().exists());
    let owner = registry.prepare_new(&root.0).unwrap();
    wait(owner.ready()).unwrap();
    assert!(!root.staging().exists());
    assert_ne!(root.controller_hash(), interrupted);
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_stop_or_a_lost_caller_keeps_the_keys_locked_until_the_host_has_stopped() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let embedding = HostEmbedding {
        prepare_interfaces: Some(Box::new(move |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(vec![])
        })),
        ..HostEmbedding::default()
    };
    let owner = registry.start_new(&root.0, embedding).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let expected = root.controller_hash();
    let mut cancelled = Box::pin(owner.network_ready());
    assert!(cancelled
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    drop(cancelled);
    drop(registry.shutdown().unwrap());
    assert!(matches!(
        registry.open_existing(&root.0, HostEmbedding::default()),
        Err(AppBootstrapError::CleanupPending { .. })
    ));
    assert!(matches!(
        KeyOwner::open_existing(root.controller(), expected),
        Err(KeyFailure::Busy)
    ));
    release_tx.send(()).unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert_eq!(local(&owner), ServiceLocalStatus::Closed);
    drop(KeyOwner::open_existing(root.controller(), expected).unwrap());
    let reopened = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    wait(reopened.ready()).unwrap();
    wait(reopened.network_ready()).unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert_eq!(local(&reopened), ServiceLocalStatus::Closed);
    assert_eq!(
        KeyOwner::open_existing(root.controller(), expected)
            .unwrap()
            .identity_hash(),
        expected
    );
}

#[test]
fn reopening_restores_an_enabled_identity_without_a_call_from_the_ui() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry
        .start_new(&root.0, HostEmbedding::default())
        .unwrap();
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    let catalog = owner.identities().unwrap();
    let created = wait(catalog.create_or_recover(
        CreateRequestId {
            scope: wait(catalog.creation_scope()).unwrap(),
            nonce: [71; 32],
        },
        CreateKey::Generate,
        core::Metadata::new("saved messaging identity", None).unwrap(),
        vec![],
    ))
    .unwrap();
    let core::OperationResult::Created { identity } = created.result else {
        panic!("not created: {:?}", created.result);
    };
    let reference = wait(catalog.identities())
        .unwrap()
        .into_iter()
        .find(|record| record.id == identity)
        .unwrap()
        .reference();
    let client = catalog.identity(reference).unwrap();
    for target in [
        core::TransitionTarget::AddService(prns_service_runtime_uniffi::group_service()),
        core::TransitionTarget::Enable,
    ] {
        let deadline = Instant::now() + Duration::from_secs(10);
        let prepared = wait(client.prepare(target)).unwrap();
        let token = wait(catalog.reserve(prepared.clone(), core::CommandDigest([72; 32]))).unwrap();
        wait(client.begin(token, prepared.clone())).unwrap();
        while !matches!(
            wait(catalog.operation(token, Command::Transition(prepared.clone()))).unwrap(),
            core::OperationState::Completed(_)
        ) {
            assert!(Instant::now() < deadline, "the transition stalled");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let before = wait(client.snapshot()).unwrap();
    assert_eq!(before.runtime, core::RuntimeStatus::Running);
    let controller = root.controller_hash();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert!(wait(client.snapshot()).is_err());
    let reopened = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    wait(reopened.ready()).unwrap();
    wait(reopened.network_ready()).unwrap();
    let restored = reopened.identities().unwrap().identity(reference).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = wait(restored.snapshot()).unwrap();
        assert_eq!(snapshot.identity, before.identity);
        assert!(snapshot.last_error.is_none());
        if snapshot.runtime == core::RuntimeStatus::Running {
            break;
        }
        assert!(Instant::now() < deadline, "the identity did not restart");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(root.controller_hash(), controller);
    let borrowed = registry.owner().unwrap();
    assert!(Arc::ptr_eq(&borrowed, &reopened));
    drop(reopened);
    assert_eq!(
        wait(restored.snapshot()).unwrap().runtime,
        core::RuntimeStatus::Running
    );
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert_eq!(local(&borrowed), ServiceLocalStatus::Closed);
}

#[test]
fn saved_connections_stay_editable_after_a_close_and_removed_defaults_stay_removed() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(disabled_profiles);
    let owner = registry
        .start_new(&root.0, HostEmbedding::default())
        .unwrap();
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    let settings = registry.connection_profiles().unwrap();
    let initial = wait(settings.snapshot()).unwrap();
    assert_eq!(initial.profiles.len(), 2);
    assert!(initial.profiles.iter().all(|profile| !profile.enabled));
    assert!(owner.connection_binding().is_ok());
    wait(registry.shutdown().unwrap().wait()).unwrap();
    // No host runs, but the settings and their revision guard still work.
    let empty = wait(settings.replace(initial.guard, vec![])).unwrap();
    assert!(empty.profiles.is_empty());
    let reopened = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    wait(reopened.ready()).unwrap();
    wait(reopened.network_ready()).unwrap();
    // The reopened runtime binds the same store to its own host.
    assert!(reopened.connection_binding().is_ok());
    assert!(wait(settings.snapshot()).unwrap().profiles.is_empty());
    wait(registry.shutdown().unwrap().wait()).unwrap();
    drop((reopened, owner, registry));
    // A borrowed settings client does not keep the store open.
    assert!(wait(settings.snapshot()).is_err());
    let next = Registry::with_initial_connections(|| panic!("opening added default profiles"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let owner = loop {
        match next.open_existing(&root.0, HostEmbedding::default()) {
            Ok(owner) => break owner,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "the profile store was not released: {error}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    };
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    let saved = wait(next.connection_profiles().unwrap().snapshot()).unwrap();
    assert_eq!(saved.guard.revision, empty.guard.revision);
    assert_eq!(saved.guard.incarnation, empty.guard.incarnation);
    assert!(saved.profiles.is_empty());
    wait(next.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn stopping_networking_keeps_local_data_and_its_clients() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry
        .start_new(&root.0, HostEmbedding::default())
        .unwrap();
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    let catalog = owner.identities().unwrap();
    let first = generation(&owner);
    wait(registry.stop().unwrap().wait()).unwrap();
    assert_eq!(local(&owner), ServiceLocalStatus::Ready);
    assert!(wait(catalog.identities()).unwrap().is_empty());
    let resumed = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    assert!(Arc::ptr_eq(&owner, &resumed));
    wait(resumed.network_ready()).unwrap();
    assert!(generation(&resumed) > first);
    assert!(wait(catalog.identities()).unwrap().is_empty());
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert!(wait(catalog.identities()).is_err());
}

#[test]
fn local_data_is_usable_before_the_platform_starts_networking() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let prepared = registry.prepare_new(&root.0).unwrap();
    wait(prepared.ready()).unwrap();
    assert_eq!(generation(&prepared), 0);
    assert!(prepared.host().is_err());
    assert!(wait(prepared.identities().unwrap().identities())
        .unwrap()
        .is_empty());
    // If the platform is refused permission to run in the background, it
    // never makes the network start below; the local runtime stays usable.
    assert!(Arc::ptr_eq(&prepared, &registry.owner().unwrap()));
    let joined = registry.prepare_existing(&root.0).unwrap();
    assert!(Arc::ptr_eq(&prepared, &joined));
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let online = registry
        .open_existing(
            &root.0,
            HostEmbedding {
                prepare_interfaces: Some(Box::new(move |_| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![])
                })),
                ..HostEmbedding::default()
            },
        )
        .unwrap();
    assert!(Arc::ptr_eq(&prepared, &online));
    wait(online.network_ready()).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(generation(&online), 1);
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_network_start_during_a_local_preparation_is_refused_rather_than_reported_offline() {
    use std::sync::{Mutex, OnceLock};
    type Gate = (
        std::sync::mpsc::SyncSender<()>,
        std::sync::mpsc::Receiver<()>,
    );
    static GATE: OnceLock<Mutex<Option<Gate>>> = OnceLock::new();
    fn gated(
    ) -> Result<Vec<prns_host_runtime::connections::Profile>, prns_host_runtime::connections::Error>
    {
        let gate = GATE.get().unwrap().lock().unwrap().take().unwrap();
        gate.0.send(()).unwrap();
        gate.1.recv().unwrap();
        Ok(vec![])
    }
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    *GATE.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some((entered_tx, release_rx));
    let root = Root::new();
    let registry = Arc::new(Registry::with_initial_connections(gated));
    let prepare = {
        let registry = Arc::clone(&registry);
        let path = root.0.clone();
        std::thread::spawn(move || registry.prepare_new(path))
    };
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        registry.start_new(&root.0, HostEmbedding::default()),
        Err(AppBootstrapError::StartInProgress)
    ));
    release_tx.send(()).unwrap();
    let prepared = prepare.join().unwrap().unwrap();
    wait(prepared.ready()).unwrap();
    assert_eq!(generation(&prepared), 0);
    let online = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    assert!(Arc::ptr_eq(&prepared, &online));
    wait(online.network_ready()).unwrap();
    assert_eq!(generation(&online), 1);
    wait(registry.shutdown().unwrap().wait()).unwrap();
}
