#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::error::{
    CleanupFailure, CloseError, LocalUnavailable, NetworkError, NetworkUnavailable, OpenError,
    StartNetworkingError, StopNetworkingError,
};
use super::lifecycle;
use super::options::NetworkStart;
use super::state::{Owner, Release, Retry, Shared};
use super::status::{CleanupRetry, LocalStatus, NetworkGeneration, NetworkStatus};
use super::ServiceRuntime;
use crate::worker::Observers;
use prns_host_runtime::owner::SessionError;
use prns_host_runtime::{ApplicationEventDispatch, HostEmbedding};
use std::{
    future::Future,
    pin::{pin, Pin},
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(10);
const NONE: NetworkGeneration = NetworkGeneration::new(0);
const FIRST: NetworkGeneration = NetworkGeneration::new(1);
const SECOND: NetworkGeneration = NetworkGeneration::new(2);

fn wait<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async { tokio::time::timeout(WAIT, future).await })
        .expect("the wait timed out")
}

fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn host() -> prns_host::HostConfig {
    prns_host::HostConfig {
        identity: prns_host::IdentityConfig::GenerateEphemeral,
        persistence: prns_host::PersistenceConfig::Ephemeral,
        role: prns_host::HostRole::Endpoint,
        destinations: vec![],
        required_capabilities: vec![],
        limits: prns_host::PrnsLimits::balanced(),
    }
}

fn start() -> NetworkStart {
    NetworkStart {
        host: host(),
        embedding: HostEmbedding::default(),
    }
}

/// A runtime whose lifecycle the test plays by hand.
fn runtime() -> (ServiceRuntime, Arc<Shared>) {
    let shared = Arc::new(Shared::new(Observers::default()));
    (
        ServiceRuntime {
            shared: shared.clone(),
        },
        shared,
    )
}

fn panicked(cause: &CleanupFailure) -> bool {
    matches!(cause, CleanupFailure::LifecyclePanicked)
}

fn host_busy(cause: &NetworkError) -> bool {
    matches!(cause, NetworkError::HostStop(SessionError::Busy))
}

fn network_cleanup(cause: &CleanupFailure) -> bool {
    matches!(cause, CleanupFailure::Network(cause) if host_busy(cause))
}

#[test]
fn a_start_while_one_is_starting_is_refused_with_its_generation() {
    let (runtime, _shared) = runtime();
    let first = runtime.start_networking(start()).unwrap();
    assert_eq!(first.generation(), FIRST);
    assert!(matches!(
        runtime.start_networking(start()),
        Err(StartNetworkingError::NetworkAlreadyStarted { generation: FIRST })
    ));
    assert!(matches!(
        runtime.status().network,
        NetworkStatus::Starting { generation: FIRST }
    ));
    assert!(matches!(poll(pin!(runtime.network_ready())), Poll::Pending));
}

#[test]
fn a_callback_dispatch_without_a_callback_is_refused_before_it_is_queued() {
    let (runtime, _shared) = runtime();
    let refused = NetworkStart {
        host: host(),
        embedding: HostEmbedding {
            application_events: ApplicationEventDispatch::EmbeddingCallback,
            ..HostEmbedding::default()
        },
    };
    assert!(matches!(
        runtime.start_networking(refused),
        Err(StartNetworkingError::EmbeddingCallbackMissing)
    ));
    assert!(matches!(runtime.status().network, NetworkStatus::Offline));
    assert_eq!(
        runtime.start_networking(start()).unwrap().generation(),
        FIRST
    );
}

#[test]
fn a_stop_supersedes_a_queued_start_and_networking_is_offline() {
    let (runtime, _shared) = runtime();
    let started = runtime.start_networking(start()).unwrap();
    let stop = runtime.stop_networking().unwrap();
    assert_eq!(stop.generation(), FIRST);
    assert!(matches!(
        *wait(started.wait()).unwrap_err(),
        NetworkError::Superseded
    ));
    assert!(matches!(wait(stop.wait()), Ok(())));
    assert!(matches!(runtime.status().network, NetworkStatus::Offline));
    assert!(matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Offline)
    ));
    // A stop while offline has already finished.
    let again = runtime.stop_networking().unwrap();
    assert_eq!(again.generation(), FIRST);
    assert!(matches!(wait(again.wait()), Ok(())));
    assert_eq!(
        runtime.start_networking(start()).unwrap().generation(),
        SECOND
    );
}

#[test]
fn a_close_answers_a_queued_start() {
    let (runtime, _shared) = runtime();
    let started = runtime.start_networking(start()).unwrap();
    let close = runtime.close();
    assert!(matches!(
        *wait(started.wait()).unwrap_err(),
        NetworkError::Closing
    ));
    assert!(matches!(runtime.status().local, LocalStatus::Closing));
    assert!(matches!(poll(pin!(close.wait())), Poll::Pending));
    assert!(matches!(
        runtime.start_networking(start()),
        Err(StartNetworkingError::Local(LocalUnavailable::Closing))
    ));
    assert!(matches!(
        runtime.stop_networking(),
        Err(StopNetworkingError::Local(LocalUnavailable::Closing))
    ));
    assert!(matches!(
        wait(runtime.ready()),
        Err(LocalUnavailable::Closing)
    ));
}

#[test]
fn a_panicking_lifecycle_abandons_cleanup_and_answers_its_queued_change() {
    let (runtime, shared) = runtime();
    let queued = runtime.start_networking(start()).unwrap();
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    lifecycle::drive(&shared, executor, async { panic!("lifecycle bug") });

    assert!(matches!(
        runtime.status().local,
        LocalStatus::Unresolved {
            cause,
            retry: CleanupRetry::Abandoned,
        } if panicked(&cause)
    ));
    assert!(matches!(
        *wait(queued.wait()).unwrap_err(),
        NetworkError::LifecyclePanicked
    ));
    // The start was never taken, so no host can be running.
    assert!(matches!(runtime.status().network, NetworkStatus::Offline));
    assert!(matches!(
        wait(runtime.ready()),
        Err(LocalUnavailable::Unresolved(cause)) if panicked(&cause)
    ));
    assert!(matches!(
        wait(runtime.close().wait()),
        Err(CloseError::CleanupAbandoned { cause }) if panicked(&cause)
    ));
    assert!(matches!(
        runtime.stop_networking(),
        Err(StopNetworkingError::Local(LocalUnavailable::Unresolved(cause))) if panicked(&cause)
    ));
    assert!(matches!(
        runtime.start_networking(start()),
        Err(StartNetworkingError::Local(LocalUnavailable::Unresolved(cause))) if panicked(&cause)
    ));
    assert!(matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Local(LocalUnavailable::Unresolved(cause))) if panicked(&cause)
    ));
    // The close changed nothing.
    assert!(matches!(
        runtime.status().local,
        LocalStatus::Unresolved {
            cause,
            retry: CleanupRetry::Abandoned,
        } if panicked(&cause)
    ));
}

#[test]
fn a_retryable_cleanup_moves_only_on_close_and_an_abandoned_one_never_moves() {
    let (runtime, shared) = runtime();
    let close = runtime.close();
    assert!(matches!(runtime.status().local, LocalStatus::Closing));
    let cause = Arc::new(NetworkError::HostStop(SessionError::Busy));
    let mut retry = pin!(shared.cleanup_failed(cause.clone()));
    assert!(matches!(poll(retry.as_mut()), Poll::Pending));
    assert!(matches!(
        wait(close.wait()),
        Err(CloseError::CleanupFailed { cause }) if network_cleanup(&cause)
    ));
    assert!(matches!(
        runtime.status().network,
        NetworkStatus::Unresolved {
            generation: NONE,
            cause,
            retry: CleanupRetry::Available,
        } if host_busy(&cause)
    ));

    // Network changes neither retry the cleanup nor move it.
    assert!(matches!(
        runtime.stop_networking(),
        Err(StopNetworkingError::Local(LocalUnavailable::Unresolved(cause))) if network_cleanup(&cause)
    ));
    assert!(matches!(
        runtime.start_networking(start()),
        Err(StartNetworkingError::Local(LocalUnavailable::Unresolved(cause))) if network_cleanup(&cause)
    ));
    assert!(matches!(poll(retry.as_mut()), Poll::Pending));
    assert!(matches!(
        runtime.status().local,
        LocalStatus::Unresolved {
            cause,
            retry: CleanupRetry::Available,
        } if network_cleanup(&cause)
    ));

    // Only a close retries.
    let again = runtime.close();
    assert!(matches!(runtime.status().local, LocalStatus::Closing));
    assert!(matches!(
        poll(retry.as_mut()),
        Poll::Ready(Retry::Requested)
    ));
    assert!(matches!(poll(pin!(again.wait())), Poll::Pending));

    // The retry did not release the host either, and no retry is left.
    shared.closed(
        Ok(()),
        Release::Unresolved {
            cause: cause.clone(),
            retry: CleanupRetry::Abandoned,
        },
    );
    assert!(matches!(
        wait(again.wait()),
        Err(CloseError::CleanupAbandoned { cause }) if network_cleanup(&cause)
    ));
    assert!(matches!(
        runtime.status().network,
        NetworkStatus::Unresolved {
            generation: NONE,
            cause,
            retry: CleanupRetry::Abandoned,
        } if host_busy(&cause)
    ));
    assert!(matches!(
        wait(runtime.close().wait()),
        Err(CloseError::CleanupAbandoned { cause }) if network_cleanup(&cause)
    ));
    drop(runtime);
    assert!(matches!(
        shared.status().local,
        LocalStatus::Unresolved {
            cause,
            retry: CleanupRetry::Abandoned,
        } if network_cleanup(&cause)
    ));
}

#[test]
fn an_open_failure_keeps_its_cause_while_close_succeeds() {
    let (runtime, shared) = runtime();
    let queued = runtime.start_networking(start()).unwrap();
    shared.open_failed(OpenError::CatalogPanicked);
    assert!(matches!(
        *wait(queued.wait()).unwrap_err(),
        NetworkError::LocalUnavailable
    ));
    assert!(matches!(runtime.status().network, NetworkStatus::Offline));
    assert!(matches!(
        wait(runtime.ready()),
        Err(LocalUnavailable::Failed(cause)) if matches!(*cause, OpenError::CatalogPanicked)
    ));
    assert!(matches!(wait(runtime.close().wait()), Ok(())));
    assert!(matches!(
        runtime.status().local,
        LocalStatus::Failed { cause } if matches!(*cause, OpenError::CatalogPanicked)
    ));
    assert!(matches!(
        runtime.stop_networking(),
        Err(StopNetworkingError::Local(LocalUnavailable::Failed(cause)))
            if matches!(*cause, OpenError::CatalogPanicked)
    ));
    assert!(matches!(
        wait(runtime.network_ready()),
        Err(NetworkUnavailable::Local(LocalUnavailable::Failed(cause)))
            if matches!(*cause, OpenError::CatalogPanicked)
    ));
}

#[test]
fn a_cleanup_failure_is_not_retried_once_the_owner_is_gone() {
    let (runtime, shared) = runtime();
    drop(runtime);
    assert!(matches!(shared.status().local, LocalStatus::Closing));
    assert!(matches!(shared.subscribe().borrow().owner, Owner::Dropped));
    let cause = Arc::new(NetworkError::HostStop(SessionError::Busy));
    assert!(matches!(
        wait(shared.cleanup_failed(cause)),
        Retry::OwnerGone
    ));
    // Nobody can retry, so the failure is not offered as retryable.
    assert!(matches!(shared.status().local, LocalStatus::Closing));
}

#[test]
fn dropping_the_owner_during_a_failed_cleanup_retries_once() {
    let (runtime, shared) = runtime();
    let close = runtime.close();
    let cause = Arc::new(NetworkError::HostStop(SessionError::Busy));
    let mut retry = pin!(shared.cleanup_failed(cause.clone()));
    assert!(matches!(poll(retry.as_mut()), Poll::Pending));
    // Dropping the runtime asks it to close, as `close` does.
    drop(runtime);
    assert!(matches!(
        poll(retry.as_mut()),
        Poll::Ready(Retry::Requested)
    ));
    assert!(matches!(
        wait(shared.cleanup_failed(cause.clone())),
        Retry::OwnerGone
    ));
    shared.closed(
        Ok(()),
        Release::Unresolved {
            cause,
            retry: CleanupRetry::Abandoned,
        },
    );
    assert!(matches!(
        wait(close.wait()),
        Err(CloseError::CleanupAbandoned { cause }) if network_cleanup(&cause)
    ));
}

/// Tests that need a storage worker, so that local data is ready.
#[cfg(unix)]
mod ready {
    use super::*;
    use crate::runtime::options::{
        AnnouncePolicy, CarrierOptions, RuntimeOptions, StartupRecovery,
    };
    use crate::runtime::state::Next;
    use crate::worker::ServiceWorker;
    use crate::OpenMode;
    use std::{cell::OnceCell, num::NonZeroUsize};

    fn options() -> RuntimeOptions {
        RuntimeOptions {
            startup_recovery: StartupRecovery::Dormant,
            queue_capacity: NonZeroUsize::new(32).unwrap(),
            identity_budget: prns_identities_runtime::Budget {
                capacity: prns_identities_runtime::Resources {
                    held_keys: 4,
                    destinations: 8,
                    request_handlers: 8,
                    links: 32,
                    queue_slots: 256,
                },
                infrastructure_reserve: prns_identities_runtime::Resources::ZERO,
            },
            cache_bytes_per_identity: 1 << 20,
            total_cache_bytes: 4 << 20,
            group_client: prns_groups::ClientLimits::default(),
            validation_cache_entries: NonZeroUsize::new(4).unwrap(),
            retention: prns_groups::retained::Limits {
                max_operations: 32,
                max_bytes: 2 << 20,
                ..Default::default()
            },
            catalog: prns_groups::enrollment::CatalogLimits::default(),
            #[cfg(feature = "archive")]
            archive: crate::runtime::options::GroupArchive::Off,
            carrier: CarrierOptions {
                operations: 16,
                outgoing_links: 8,
                sync: prns_groups_reticulum::Limits {
                    max_frame_bytes: 131_072,
                    max_page_items: 8,
                    max_peers: 4,
                    inbound_jobs: 16,
                    exchange_timeout: Duration::from_secs(5),
                },
                enrollment: prns_groups_reticulum::enrollment::Limits {
                    max_frame_bytes: prns_groups_reticulum::enrollment::MAX_FRAME_BYTES,
                    inbound_jobs: 4,
                    exchange_timeout: Duration::from_secs(5),
                },
            },
            sync_policy: prns_groups::SyncPolicy::default(),
            announce: AnnouncePolicy::ManualOnly,
            #[cfg(feature = "connections")]
            connections: crate::runtime::options::SavedConnections::Off,
        }
    }

    fn worker(root: &tempfile::TempDir) -> Arc<ServiceWorker> {
        let options = options().checked().unwrap();
        match ServiceWorker::open(
            root.path().join("runtime"),
            OpenMode::CreateNew,
            options,
            Observers::default(),
        ) {
            Ok(worker) => Arc::new(worker),
            Err(_) => panic!("the storage worker did not open"),
        }
    }

    fn close(worker: &ServiceWorker) {
        assert!(matches!(wait(worker.close()), Ok(())));
    }

    #[test]
    fn an_abandoned_network_cleanup_refuses_network_changes_and_close_reports_it() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, shared) = runtime();
        let worker = worker(&root);
        assert!(shared.opened(&worker));
        wait(runtime.ready()).unwrap();

        let started = runtime.start_networking(start()).unwrap();
        let mut state = shared.subscribe();
        assert!(matches!(
            wait(shared.next(&mut state)),
            Next::Start {
                generation: FIRST,
                ..
            }
        ));
        // A stop waits behind the running start, and a second stop joins it.
        let stop = runtime.stop_networking().unwrap();
        let joined = runtime.stop_networking().unwrap();
        assert_eq!(joined.generation(), FIRST);
        assert!(matches!(
            runtime.status().network,
            NetworkStatus::Stopping { generation: FIRST }
        ));
        assert!(matches!(
            runtime.start_networking(start()),
            Err(StartNetworkingError::Stopping { generation: FIRST })
        ));
        assert!(matches!(
            shared.still_starting(FIRST),
            Err(NetworkError::Superseded)
        ));
        shared.start_failed(FIRST, NetworkError::Superseded, Release::Complete);
        assert!(matches!(
            *wait(started.wait()).unwrap_err(),
            NetworkError::Superseded
        ));

        // The host could not be released, and no retry can help.
        assert!(matches!(
            wait(shared.next(&mut state)),
            Next::Stop { generation: FIRST }
        ));
        let cause = Arc::new(NetworkError::HostStop(SessionError::Busy));
        shared.stop_finished(
            FIRST,
            Release::Unresolved {
                cause: cause.clone(),
                retry: CleanupRetry::Abandoned,
            },
        );
        assert!(host_busy(&wait(stop.wait()).unwrap_err()));
        assert!(host_busy(&wait(joined.wait()).unwrap_err()));
        assert!(matches!(
            runtime.stop_networking(),
            Err(StopNetworkingError::Unresolved {
                generation: FIRST,
                cause,
            }) if host_busy(&cause)
        ));
        assert!(matches!(
            runtime.start_networking(start()),
            Err(StartNetworkingError::Unresolved {
                generation: FIRST,
                cause,
            }) if host_busy(&cause)
        ));
        assert!(matches!(
            wait(runtime.network_ready()),
            Err(NetworkUnavailable::Unresolved {
                generation: FIRST,
                cause,
            }) if host_busy(&cause)
        ));
        // Local data stays usable.
        assert_eq!(
            wait(runtime.identities().unwrap().identities()).unwrap(),
            vec![]
        );

        let completion = runtime.close();
        assert!(matches!(wait(shared.next(&mut state)), Next::Close));
        close(&worker);
        shared.closed(
            Ok(()),
            Release::Unresolved {
                cause,
                retry: CleanupRetry::Abandoned,
            },
        );
        assert!(matches!(
            wait(completion.wait()),
            Err(CloseError::CleanupAbandoned { cause }) if network_cleanup(&cause)
        ));
    }

    #[test]
    fn a_panicking_lifecycle_answers_the_running_and_the_queued_change() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, shared) = runtime();
        let worker = worker(&root);
        assert!(shared.opened(&worker));
        let started = runtime.start_networking(start()).unwrap();
        let stop = OnceCell::new();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        lifecycle::drive(&shared, executor, async {
            let mut state = shared.subscribe();
            assert!(matches!(
                shared.next(&mut state).await,
                Next::Start {
                    generation: FIRST,
                    ..
                }
            ));
            assert!(stop.set(shared.request_stop().unwrap()).is_ok());
            panic!("lifecycle bug");
        });
        let stop = stop.into_inner().unwrap();

        assert!(matches!(
            *wait(started.wait()).unwrap_err(),
            NetworkError::LifecyclePanicked
        ));
        assert!(matches!(
            *wait(stop.wait()).unwrap_err(),
            NetworkError::LifecyclePanicked
        ));
        assert!(matches!(
            runtime.status().local,
            LocalStatus::Unresolved {
                cause,
                retry: CleanupRetry::Abandoned,
            } if panicked(&cause)
        ));
        // The host may still run, and nothing can stop it now.
        assert!(matches!(
            runtime.status().network,
            NetworkStatus::Unresolved {
                generation: FIRST,
                cause,
                retry: CleanupRetry::Abandoned,
            } if matches!(*cause, NetworkError::LifecyclePanicked)
        ));
        assert!(matches!(
            runtime.identities(),
            Err(LocalUnavailable::Unresolved(cause)) if panicked(&cause)
        ));
        assert!(matches!(
            wait(runtime.close().wait()),
            Err(CloseError::CleanupAbandoned { cause }) if panicked(&cause)
        ));
        assert!(matches!(
            runtime.stop_networking(),
            Err(StopNetworkingError::Local(LocalUnavailable::Unresolved(cause))) if panicked(&cause)
        ));
        close(&worker);
    }
}
