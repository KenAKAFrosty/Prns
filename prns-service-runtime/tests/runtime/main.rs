//! The runtime through its public API: opening local data, host generations,
//! closing, retrying a failed cleanup, and two runtimes reaching each other.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

#[cfg(feature = "connections")]
mod connections;
mod local;
#[cfg(all(feature = "contact-card", feature = "archive"))]
mod network;
mod recovery;

use prns_host_runtime::{owner::SessionError, HostEmbedding};
use prns_identities_core as core;
use prns_service_runtime::{
    CatalogError, LocalStatus, LocalUnavailable, NetworkError, NetworkStatus, NetworkUnavailable,
    Networking, OpenError, OpenMode, RuntimeOptions, ServiceRuntime, StartNetworkingError,
    StartupRecovery, StopNetworkingError,
};
use std::{
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    task::{Context, Wake, Waker},
};
use support::{assert_matches, journey, options, start, WAIT};

/// Run `future` on this thread. The runtime needs no async runtime from its
/// caller; this one only drives the test's own waits.
fn wait<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async { tokio::time::timeout(WAIT, future).await })
        .expect("the wait timed out")
}

/// A private parent directory. The runtime's own directory inside it does
/// not exist until a runtime creates it.
struct Root(tempfile::TempDir);
impl Root {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("runtime")
    }
}

fn open(
    root: &Root,
    mode: OpenMode,
    networking: Networking,
    options: RuntimeOptions,
) -> ServiceRuntime {
    ServiceRuntime::open(root.path(), mode, networking, options).unwrap()
}

fn online() -> Networking {
    Networking::Start(start(HostEmbedding::default()))
}

fn recovering() -> RuntimeOptions {
    RuntimeOptions {
        startup_recovery: StartupRecovery::RecoverCurrent,
        ..options()
    }
}

/// Open with a host and wait until local data and the host are ready.
fn ready(root: &Root, mode: OpenMode, options: RuntimeOptions) -> ServiceRuntime {
    let runtime = open(root, mode, online(), options);
    wait(runtime.ready()).unwrap();
    wait(runtime.network_ready()).unwrap();
    runtime
}

fn close(runtime: &ServiceRuntime) {
    assert_matches!(wait(runtime.close().wait()), Ok(()));
    let status = runtime.status();
    assert_matches!(status.local, LocalStatus::Closed);
    assert_matches!(status.network, NetworkStatus::Offline);
}

/// A host start that waits in interface preparation until released.
struct Gate {
    entered: mpsc::Receiver<()>,
    release: mpsc::SyncSender<()>,
}
impl Gate {
    fn entered(&self) {
        self.entered.recv_timeout(WAIT).unwrap();
    }

    fn release(&self) {
        self.release.send(()).unwrap();
    }
}

fn blocked() -> (HostEmbedding, Gate) {
    let (entered_tx, entered) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let embedding = HostEmbedding {
        prepare_interfaces: Some(Box::new(move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(WAIT);
            Ok(vec![])
        })),
        ..HostEmbedding::default()
    };
    (embedding, Gate { entered, release })
}

#[test]
fn the_runtime_needs_no_async_runtime_and_reopens_what_it_stored() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let generation = wait(runtime.network_ready()).unwrap();
    assert_eq!(generation.get(), 1);
    let status = runtime.status();
    assert_matches!(status.local, LocalStatus::Ready);
    assert_matches!(status.network, NetworkStatus::Ready { generation: current } if current == generation);
    let host = runtime.host().unwrap();
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::create(&catalog, 1, None));
    let reference = identity.reference();
    let closed = runtime.close();
    // Dropping the runtime cancels nothing; the close finishes on its own.
    drop(runtime);
    assert_matches!(wait(closed.wait()), Ok(()));
    assert_matches!(
        wait(catalog.identities()),
        Err(core::ApiError::Submission {
            reason: core::SubmissionFailure::Closed
        })
    );
    assert_eq!(host.identity_hash(), Err(SessionError::Stopped));

    let reopened = ready(&root, OpenMode::OpenExisting, options());
    let references: Vec<_> = wait(reopened.identities().unwrap().identities())
        .unwrap()
        .iter()
        .map(|record| record.reference())
        .collect();
    assert_eq!(references, vec![reference]);
    close(&reopened);

    let again = open(&root, OpenMode::CreateNew, Networking::Offline, options());
    assert_matches!(
        wait(again.ready()),
        Err(LocalUnavailable::Failed(cause)) if matches!(*cause, OpenError::Catalog(CatalogError::Directory(_)))
    );
    assert_matches!(wait(again.close().wait()), Ok(()));
    assert!(root.path().join("identities").exists());
}

#[test]
fn one_host_runs_at_a_time_and_a_stopped_network_is_offline() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let first = wait(runtime.network_ready()).unwrap();
    assert_matches!(
        runtime.start_networking(start(HostEmbedding::default())).err(),
        Some(StartNetworkingError::NetworkAlreadyStarted { generation }) if generation == first
    );
    let host = runtime.host().unwrap();
    let stop = runtime.stop_networking().unwrap();
    // A second stop joins the first, or finds the host already stopped.
    let joined = runtime.stop_networking().unwrap();
    assert_eq!([stop.generation(), joined.generation()], [first, first]);
    assert_matches!(wait(stop.wait()), Ok(()));
    assert_matches!(wait(joined.wait()), Ok(()));
    assert_matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Offline)
    );
    assert_matches!(runtime.status().network, NetworkStatus::Offline);
    assert_matches!(runtime.host().err(), Some(NetworkUnavailable::Offline));
    assert_eq!(host.identity_hash(), Err(SessionError::Stopped));
    let idle = runtime.stop_networking().unwrap();
    assert_eq!(idle.generation(), first);
    assert_matches!(wait(idle.wait()), Ok(()));

    let second = runtime
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert_eq!(second.generation().get(), 2);
    assert_matches!(wait(second.wait()), Ok(()));
    assert_eq!(wait(runtime.network_ready()).unwrap(), second.generation());
    close(&runtime);

    assert_matches!(
        runtime
            .start_networking(start(HostEmbedding::default()))
            .err(),
        Some(StartNetworkingError::Local(LocalUnavailable::Closed))
    );
    assert_matches!(
        runtime.stop_networking().err(),
        Some(StopNetworkingError::Local(LocalUnavailable::Closed))
    );
    assert_matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Local(LocalUnavailable::Closed))
    );
    assert_matches!(wait(runtime.close().wait()), Ok(()));
}

#[test]
fn a_failed_open_is_inspectable_and_refuses_network_changes() {
    let root = Root::new();
    let runtime = open(&root, OpenMode::OpenExisting, online(), options());
    let failure = match wait(runtime.ready()) {
        Err(LocalUnavailable::Failed(cause)) => cause,
        other => panic!("{other:?}"),
    };
    assert_matches!(*failure, OpenError::Catalog(CatalogError::Directory(_)));
    let status = runtime.status();
    assert_matches!(status.local, LocalStatus::Failed { cause } if Arc::ptr_eq(&cause, &failure));
    assert_matches!(status.network, NetworkStatus::Offline);
    assert_matches!(
        runtime.identities().err(),
        Some(LocalUnavailable::Failed(cause)) if Arc::ptr_eq(&cause, &failure)
    );
    assert_matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Local(LocalUnavailable::Failed(cause))) if Arc::ptr_eq(&cause, &failure)
    );
    assert_matches!(
        runtime
            .start_networking(start(HostEmbedding::default()))
            .err(),
        Some(StartNetworkingError::Local(LocalUnavailable::Failed(_)))
    );
    assert_matches!(
        runtime.stop_networking().err(),
        Some(StopNetworkingError::Local(LocalUnavailable::Failed(_)))
    );
    assert_matches!(wait(runtime.close().wait()), Ok(()));
    assert_matches!(runtime.status().local, LocalStatus::Failed { cause } if Arc::ptr_eq(&cause, &failure));
    assert!(!root.path().exists());
}

#[test]
fn local_data_is_ready_while_a_host_start_is_blocked_and_close_still_drains() {
    let root = Root::new();
    let (embedding, gate) = blocked();
    let runtime = open(
        &root,
        OpenMode::CreateNew,
        Networking::Start(start(embedding)),
        options(),
    );
    gate.entered();
    wait(runtime.ready()).unwrap();
    assert_matches!(runtime.status().network, NetworkStatus::Starting { generation } if generation.get() == 1);
    let catalog = runtime.identities().unwrap();
    assert!(wait(catalog.identities()).unwrap().is_empty());
    // Dropping a readiness wait cancels nothing.
    let mut pending = Box::pin(runtime.network_ready());
    assert!(pending
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    drop(pending);

    let closed = runtime.close();
    assert_matches!(runtime.status().local, LocalStatus::Closing);
    assert_matches!(runtime.identities().err(), Some(LocalUnavailable::Closing));
    assert_matches!(wait(runtime.ready()), Err(LocalUnavailable::Closing));
    assert_matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Local(LocalUnavailable::Closing))
    );
    gate.release();
    assert_matches!(wait(closed.wait()), Ok(()));
    assert_matches!(runtime.status().local, LocalStatus::Closed);
    assert_matches!(runtime.status().network, NetworkStatus::Offline);
    assert!(root.path().join("identities").exists());
}

#[test]
fn a_platform_callback_is_kept_until_its_host_stops() {
    let root = Root::new();
    let retained = Arc::new(());
    let embedding = |retained: &Arc<()>| {
        let callback = retained.clone();
        HostEmbedding {
            on_event: Some(Box::new(move |_| {
                let _ = Arc::strong_count(&callback);
            })),
            ..HostEmbedding::default()
        }
    };
    let runtime = open(
        &root,
        OpenMode::CreateNew,
        Networking::Start(start(embedding(&retained))),
        options(),
    );
    wait(runtime.ready()).unwrap();
    wait(runtime.network_ready()).unwrap();
    assert_eq!(Arc::strong_count(&retained), 2);
    assert_matches!(wait(runtime.stop_networking().unwrap().wait()), Ok(()));
    assert_eq!(Arc::strong_count(&retained), 1);
    let restarted = runtime
        .start_networking(start(embedding(&retained)))
        .unwrap();
    assert_matches!(wait(restarted.wait()), Ok(()));
    assert_eq!(Arc::strong_count(&retained), 2);
    close(&runtime);
    assert_eq!(Arc::strong_count(&retained), 1);
}

/// Blocks the thread that first wakes it until released. As the waker of a
/// catalog reply it holds the storage worker inside that reply.
struct Hold {
    entered: mpsc::SyncSender<()>,
    release: Mutex<mpsc::Receiver<()>>,
    woken: AtomicBool,
}
impl Wake for Hold {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.woken.swap(true, Ordering::SeqCst) {
            let _ = self.entered.send(());
            let _ = self.release.lock().unwrap().recv_timeout(WAIT);
        }
    }
}

#[test]
fn close_fences_the_borrowed_host_before_the_storage_worker_drains() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, options());
    let host = runtime.host().unwrap();
    let catalog = runtime.identities().unwrap();
    let (entered_tx, entered) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let waker = Waker::from(Arc::new(Hold {
        entered: entered_tx,
        release: Mutex::new(release_rx),
        woken: AtomicBool::new(false),
    }));
    // A reply that is ready before the waker is registered cannot hold the
    // worker, so ask again until one is pending.
    let held = (0..32).find_map(|_| {
        let mut reply = Box::pin(catalog.creation_scope());
        reply
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
            .then_some(reply)
    });
    let held = held.expect("no catalog reply was pending");
    entered.recv_timeout(WAIT).unwrap();

    let closed = runtime.close();
    let mut closing = Box::pin(closed.wait());
    assert!(closing
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    assert_matches!(runtime.status().local, LocalStatus::Closing);
    assert_eq!(
        host.events().lifecycle().state,
        prns_host::LifecycleState::Running
    );
    assert_eq!(
        wait(host.execute(prns_host::HostCommand::AttachTcpServer {
            bind: "127.0.0.1:0".into(),
            bitrate: prns_host::Bitrate::Auto,
        })),
        Err(SessionError::Stopped)
    );
    assert!(wait(host.snapshot()).unwrap().interfaces.is_empty());
    // The worker finishes the reply it accepted even though its waiter is
    // gone.
    drop(held);
    release.send(()).unwrap();
    assert_matches!(wait(closing), Ok(()));
    assert!(host.events().lifecycle().state.is_terminal());
}

#[test]
fn a_failed_host_start_keeps_local_data_and_a_fresh_start_succeeds() {
    let root = Root::new();
    let failing = HostEmbedding {
        prepare_interfaces: Some(Box::new(|_| {
            Err(prns_host_runtime::HostStartError::Runtime(
                "offline fixture".into(),
            ))
        })),
        ..HostEmbedding::default()
    };
    let runtime = open(
        &root,
        OpenMode::CreateNew,
        Networking::Start(start(failing)),
        options(),
    );
    wait(runtime.ready()).unwrap();
    let failed = match wait(runtime.network_ready()) {
        Err(NetworkUnavailable::Failed { generation, cause }) if generation.get() == 1 => cause,
        other => panic!("{other:?}"),
    };
    assert_matches!(
        &*failed,
        NetworkError::HostStart(SessionError::Start(prns_host_runtime::HostStartError::Runtime(reason)))
            if reason == "offline fixture"
    );
    let status = runtime.status();
    assert_matches!(status.local, LocalStatus::Ready);
    assert_matches!(status.network, NetworkStatus::Failed { cause, .. } if Arc::ptr_eq(&cause, &failed));
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::create(&catalog, 62, None));
    let before = wait(identity.snapshot()).unwrap();

    // A stop clears the failure.
    let cleared = runtime.stop_networking().unwrap();
    assert_eq!(cleared.generation().get(), 1);
    assert_matches!(wait(cleared.wait()), Ok(()));
    assert_matches!(runtime.status().network, NetworkStatus::Offline);
    let started = runtime
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert_eq!(started.generation().get(), 2);
    assert_matches!(wait(started.wait()), Ok(()));
    assert_eq!(wait(identity.snapshot()).unwrap().identity, before.identity);
    assert_matches!(wait(runtime.stop_networking().unwrap().wait()), Ok(()));
    assert_eq!(wait(catalog.identities()).unwrap().len(), 1);
    close(&runtime);
}

#[test]
fn a_stop_during_a_host_start_supersedes_it_without_recovering_identities() {
    let root = Root::new();
    let runtime = ready(&root, OpenMode::CreateNew, recovering());
    let catalog = runtime.identities().unwrap();
    let identity = wait(support::configured(&catalog, 63, None));
    assert_matches!(
        wait(support::transition(
            &catalog,
            &identity,
            core::TransitionTarget::Enable
        )),
        core::OperationResult::Enabled { .. }
    );
    let before = wait(support::running(&identity));
    assert_matches!(wait(runtime.stop_networking().unwrap().wait()), Ok(()));

    let (embedding, gate) = blocked();
    let started = runtime.start_networking(start(embedding)).unwrap();
    gate.entered();
    let stop = runtime.stop_networking().unwrap();
    assert_eq!(stop.generation(), started.generation());
    assert_matches!(
        runtime.status().network,
        NetworkStatus::Stopping { generation } if generation == started.generation()
    );
    assert_matches!(
        runtime.start_networking(start(HostEmbedding::default())).err(),
        Some(StartNetworkingError::Stopping { generation }) if generation == started.generation()
    );
    assert_eq!(
        wait(identity.snapshot()).unwrap().runtime,
        core::RuntimeStatus::Unavailable
    );
    gate.release();
    assert_matches!(wait(started.wait()), Err(cause) if matches!(*cause, NetworkError::Superseded));
    assert_matches!(wait(stop.wait()), Ok(()));
    let after = wait(identity.snapshot()).unwrap();
    assert_eq!(after.identity, before.identity);
    assert_eq!(after.runtime, core::RuntimeStatus::Unavailable);
    assert_matches!(runtime.status().network, NetworkStatus::Offline);
    close(&runtime);
}

#[test]
fn an_offline_runtime_reads_and_reopens_without_a_host() {
    let root = Root::new();
    let runtime = open(&root, OpenMode::CreateNew, Networking::Offline, options());
    wait(runtime.ready()).unwrap();
    assert_matches!(runtime.status().network, NetworkStatus::Offline);
    assert_matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Offline)
    );
    assert_matches!(runtime.host().err(), Some(NetworkUnavailable::Offline));
    let identity = wait(support::create(&runtime.identities().unwrap(), 93, None));
    let before = wait(identity.snapshot()).unwrap().identity;
    close(&runtime);

    let reopened = open(
        &root,
        OpenMode::OpenExisting,
        Networking::Offline,
        options(),
    );
    wait(reopened.ready()).unwrap();
    assert_eq!(
        wait(reopened.identities().unwrap().identities()).unwrap(),
        vec![before]
    );
    let started = reopened
        .start_networking(start(HostEmbedding::default()))
        .unwrap();
    assert_eq!(started.generation().get(), 1);
    assert_matches!(wait(started.wait()), Ok(()));
    close(&reopened);
}
