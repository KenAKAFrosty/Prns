//! Saved connection profiles bound to each host the runtime starts.
use super::*;
use prns_host_runtime::connections::{
    self, BindingClient, BindingPhase, Profile, ProfileId, ProfileOwner,
};
use prns_host_runtime::{HostAttachmentCleanup, HostPreparedAttachment};
use prns_service_runtime::{CleanupFailure, CleanupRetry, CloseError, SavedConnections};
use std::{
    num::NonZeroUsize,
    sync::atomic::AtomicUsize,
    time::{Duration, Instant},
};

/// The profile store, in a private directory beside the runtime's. The
/// caller owns it.
fn profiles(root: &Root, profile: Profile) -> Arc<ProfileOwner> {
    let directory = root.0.path().join("connections");
    prns_storage::files::create_private_directory(&directory).unwrap();
    Arc::new(
        ProfileOwner::create_new(
            directory.join("profiles.redb"),
            vec![profile],
            connections::Options {
                limits: connections::Limits {
                    profiles: 4,
                    encoded_bytes: 16 * 1024,
                },
                queue_capacity: NonZeroUsize::new(16).unwrap(),
                cache_bytes: 1 << 20,
            },
        )
        .unwrap(),
    )
}

fn bound(profiles: &Arc<ProfileOwner>) -> RuntimeOptions {
    RuntimeOptions {
        connections: SavedConnections::Bind(profiles.clone()),
        ..options()
    }
}

/// Wait until the binding has applied the saved profiles and `done` holds.
/// The binding has no change notification, so this polls with a deadline.
fn applied(binding: &BindingClient, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        let live = wait(binding.snapshot()).unwrap();
        if live.applied_revision == Some(live.saved.revision) && done() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the profiles were not applied: {live:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn connected(runtime: &ServiceRuntime) {
    let host = runtime.host().unwrap();
    applied(&runtime.connection_binding().unwrap(), || {
        wait(host.snapshot())
            .unwrap()
            .interfaces
            .iter()
            .any(|interface| interface.health == prns_host::InterfaceHealth::Connected)
    });
}

#[test]
fn saved_connections_follow_each_host_generation() {
    let root = Root::new();
    let unbound = ready(&root, OpenMode::CreateNew, options());
    assert_matches!(
        unbound.connection_binding().err(),
        Some(NetworkUnavailable::NoSavedConnections)
    );
    close(&unbound);

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let profile = Profile {
        id: ProfileId::new([0x42; 16]).unwrap(),
        label: "Local test peer".into(),
        enabled: true,
        config: connections::tcp_client_config(
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            prns_host::Bitrate::Auto,
        )
        .unwrap(),
        routing: None,
    };
    let profiles = profiles(&root, profile.clone());
    let saved = profiles.client();
    let runtime = ready(&root, OpenMode::OpenExisting, bound(&profiles));
    let first = runtime.connection_binding().unwrap();
    connected(&runtime);
    assert_matches!(wait(runtime.stop_networking().unwrap().wait()), Ok(()));
    assert_eq!(first.status().phase, BindingPhase::Closed);
    assert_matches!(
        runtime.connection_binding().err(),
        Some(NetworkUnavailable::Offline)
    );
    let before = wait(saved.snapshot()).unwrap();
    assert_matches!(
        wait(first.retry(before.guard, profile.id)),
        Err(connections::Error::Closed)
    );

    // The profiles stay editable while no host runs; the next host applies
    // what was saved.
    let mut edited = before.profiles.clone();
    edited[0].label = "Renamed while stopped".into();
    let committed = wait(saved.replace(before.guard, edited)).unwrap();
    let restarted = runtime
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert_matches!(wait(restarted.wait()), Ok(()));
    let second = runtime.connection_binding().unwrap();
    assert_ne!(second.status().generation, first.status().generation);
    connected(&runtime);
    assert_eq!(wait(second.snapshot()).unwrap().saved, committed.guard);
    close(&runtime);
    assert_eq!(second.status().phase, BindingPhase::Closed);
    // The runtime never closes the store it was lent.
    assert_eq!(wait(saved.snapshot()).unwrap(), committed);
    assert_matches!(wait(profiles.close()), Ok(()));
}

/// An automatic LAN supervisor that runs until the host retires it.
struct HeldFleet;
impl personal_rns::interfaces::ReportsStatus for HeldFleet {}
impl personal_rns::runtime::InterfaceSupervisor for HeldFleet {
    const KIND: personal_rns::interfaces::InterfaceKind =
        personal_rns::interfaces::InterfaceKind::AutoWifi;

    fn channel_tag(&self) -> &[u8] {
        b"service-runtime-cleanup-test"
    }

    fn policy(&self) -> personal_rns::interfaces::EffectiveInterfacePolicy {
        personal_rns::interfaces::tcp::policy_for_bitrate(
            personal_rns::interfaces::tcp::TCP_BITRATE_ESTIMATE,
        )
    }

    async fn run(self, _fleet: personal_rns::Fleet) {
        std::future::pending::<()>().await;
    }
}

/// The cleanup fails on its first call, waits for `gate` and fails on its
/// second, and succeeds after that.
fn cleanup(
    calls: Arc<AtomicUsize>,
    gate: tokio::sync::oneshot::Receiver<()>,
) -> HostAttachmentCleanup {
    let gate = Arc::new(Mutex::new(Some(gate)));
    Arc::new(move || {
        let calls = calls.clone();
        let gate = gate.clone();
        Box::pin(async move {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => Err("the first retirement failed".into()),
                1 => {
                    let gate = gate.lock().unwrap().take();
                    if let Some(gate) = gate {
                        let _ = gate.await;
                    }
                    Err("the second retirement failed".into())
                }
                _ => Ok(()),
            }
        })
    })
}

#[test]
fn a_connection_cleanup_failure_is_retried_only_by_close() {
    let root = Root::new();
    let profiles = profiles(
        &root,
        Profile {
            id: ProfileId::new([0x43; 16]).unwrap(),
            label: "Held LAN".into(),
            enabled: true,
            config: prns_host::InterfaceConfig::AutoLan {
                group_id: None,
                discovery_scope: None,
                discovery_port: None,
                data_port: None,
                devices: vec![],
                ignored_devices: vec![],
                multicast_address_type: None,
            },
            routing: None,
        },
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let (release, gate) = tokio::sync::oneshot::channel();
    let cleanup = cleanup(calls.clone(), gate);
    let embedding = HostEmbedding {
        auto_lan_factory: Some(Arc::new(move |host, _, _| {
            Ok(HostPreparedAttachment::ManagedSupervisor {
                attachment: host.supervise(HeldFleet),
                kind: prns_host::InterfaceKind::AutoLan,
                cleanup: cleanup.clone(),
            })
        })),
        ..HostEmbedding::default()
    };
    let runtime = open(
        &root,
        OpenMode::CreateNew,
        Networking::Start(start(embedding)),
        bound(&profiles),
    );
    wait(runtime.ready()).unwrap();
    wait(runtime.network_ready()).unwrap();
    let binding = runtime.connection_binding().unwrap();
    applied(&binding, || true);
    let host = runtime.host().unwrap();

    let first = runtime.close();
    let failure = match wait(first.wait()) {
        Err(CloseError::CleanupFailed { cause }) => cause,
        other => panic!("{other:?}"),
    };
    assert_matches!(
        &*failure,
        CleanupFailure::Network(cause) if matches!(**cause, NetworkError::ConnectionsUnbind(_))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let status = runtime.status();
    assert_matches!(
        status.local,
        LocalStatus::Unresolved { cause, retry: CleanupRetry::Available } if Arc::ptr_eq(&cause, &failure)
    );
    assert_matches!(
        status.network,
        NetworkStatus::Unresolved {
            retry: CleanupRetry::Available,
            ..
        }
    );
    assert_matches!(binding.status().cleanup_failure, Some(_));
    // The host stays up until its attachments are released.
    assert_eq!(
        host.events().lifecycle().state,
        prns_host::LifecycleState::Running
    );
    // Waiting again reports the same failure and retries nothing.
    assert_matches!(wait(first.wait()), Err(CloseError::CleanupFailed { cause }) if Arc::ptr_eq(&cause, &failure));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let retry = runtime.close();
    // The cleanup reports no progress, so this polls with a deadline.
    let deadline = Instant::now() + WAIT;
    while calls.load(Ordering::SeqCst) != 2 {
        assert!(Instant::now() < deadline, "the close was not retried");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_matches!(runtime.status().local, LocalStatus::Closing);
    // A close during the retry joins it instead of asking for another.
    let joined = runtime.close();
    assert_matches!(runtime.status().local, LocalStatus::Closing);
    release.send(()).unwrap();
    assert_matches!(wait(retry.wait()), Err(CloseError::CleanupFailed { .. }));
    assert_matches!(wait(joined.wait()), Err(CloseError::CleanupFailed { .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    assert_matches!(wait(runtime.close().wait()), Ok(()));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let status = runtime.status();
    assert_matches!(status.local, LocalStatus::Closed);
    assert_matches!(status.network, NetworkStatus::Offline);
    assert_eq!(binding.status().phase, BindingPhase::Closed);
    // The binding keeps its latest failure for inspection.
    assert_matches!(binding.status().cleanup_failure, Some(_));
    assert!(host.events().lifecycle().state.is_terminal());
    assert_matches!(wait(profiles.client().snapshot()), Ok(_));
    assert_matches!(wait(profiles.close()), Ok(()));
}
