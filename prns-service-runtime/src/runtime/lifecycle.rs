//! The lifecycle thread. It opens local data, runs network changes one at a
//! time and closes everything. Local data outlives every host generation.
use super::error::{CleanupFailure, NetworkError, OpenError};
use super::network::{self, Network};
use super::options::StartupRecovery;
use super::state::{Next, Release, Retry, Shared};
use crate::worker::{Observers, ServiceWorker, WorkerOptions};
use crate::OpenMode;
use prns_identities::api::IdentityCatalogClient;
use prns_identities_core::{ApiError, DesiredState};
use prns_storage::CloseError;
use std::{
    future::Future,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::Arc,
};
use tokio::runtime::Runtime;

const THREAD_NAME: &str = "prns-service-runtime";

/// What the lifecycle opens.
pub(super) struct Open {
    pub path: PathBuf,
    pub mode: OpenMode,
    pub options: WorkerOptions,
    pub observers: Observers,
    pub recovery: StartupRecovery,
}

/// Run the lifecycle on its own thread, on `runtime`.
pub(super) fn spawn(
    shared: Arc<Shared>,
    runtime: Runtime,
    lifecycle: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(THREAD_NAME.to_owned())
        .spawn(move || drive(&shared, runtime, lifecycle))
        .map(drop)
}

/// Poll the lifecycle to completion. If it panics, nothing can show what it
/// left running, so the executor, the host and their tasks are leaked rather
/// than torn down, and every waiter learns that cleanup was abandoned.
pub(super) fn drive(shared: &Shared, runtime: Runtime, lifecycle: impl Future<Output = ()>) {
    let mut lifecycle = Box::pin(lifecycle);
    let finished = catch_unwind(AssertUnwindSafe(|| runtime.block_on(lifecycle.as_mut())));
    match finished {
        Ok(()) => {
            drop(lifecycle);
            drop(runtime);
        }
        Err(_) => {
            std::mem::forget(lifecycle);
            std::mem::forget(runtime);
            shared.abandon(
                CleanupFailure::LifecyclePanicked,
                NetworkError::LifecyclePanicked,
            );
        }
    }
}

pub(super) async fn run(
    shared: Arc<Shared>,
    open: Open,
    mut network: Network,
    executor: tokio::runtime::Handle,
) {
    let Open {
        path,
        mode,
        options,
        observers,
        recovery,
    } = open;
    let opened = executor
        .spawn_blocking(move || ServiceWorker::open(path, mode, options, observers))
        .await;
    let worker = match opened {
        Ok(Ok(worker)) => Arc::new(worker),
        Ok(Err(error)) => return shared.open_failed(OpenError::from(error)),
        Err(_) => {
            return shared.abandon(CleanupFailure::OpenPanicked, NetworkError::LocalUnavailable)
        }
    };
    // Identities stay inactive until a host is attached.
    if let Err(error) = network::suspend(&worker).await {
        return match close_worker(&worker).await {
            Ok(()) => shared.open_failed(OpenError::Suspend(error)),
            Err(cause) => shared.abandon(cause, NetworkError::LocalUnavailable),
        };
    }
    if shared.opened(&worker) {
        let mut state = shared.subscribe();
        loop {
            match shared.next(&mut state).await {
                Next::Close => break,
                Next::Start { generation, start } => {
                    let started = match network.start(&shared, &worker, generation, *start).await {
                        Ok(published) => match recovery {
                            StartupRecovery::Dormant => Ok(published),
                            StartupRecovery::RecoverCurrent => recover_current(worker.identities())
                                .await
                                .map_err(NetworkError::Recovery)
                                .map(|()| published),
                        },
                        Err(error) => Err(error),
                    };
                    match started
                        .and_then(|published| shared.still_starting(generation).map(|()| published))
                    {
                        Ok(published) => shared.start_succeeded(generation, published),
                        Err(NetworkError::Closing) => shared.start_failed(
                            generation,
                            NetworkError::Closing,
                            Release::Complete,
                        ),
                        Err(error) => {
                            // A failed start can hold a host or a binding.
                            // Release it before another start.
                            let release = network.stop(&worker).await;
                            shared.start_failed(generation, error, release);
                        }
                    }
                }
                Next::Stop { generation } => {
                    let release = network.stop(&worker).await;
                    shared.stop_finished(generation, release);
                }
            }
        }
    }
    close(&shared, worker, network).await;
}

/// Drain the storage worker first: accepted jobs and key leases finish before
/// the host they may use is stopped.
async fn close(shared: &Shared, worker: Arc<ServiceWorker>, mut network: Network) {
    network.fence();
    let local = close_worker(&worker).await;
    drop(worker);
    let release = loop {
        match network.release_host().await {
            Release::Unresolved {
                cause,
                retry: super::status::CleanupRetry::Available,
            } if local.is_ok() => match shared.cleanup_failed(cause.clone()).await {
                Retry::Requested => continue,
                Retry::OwnerGone => {
                    break Release::Unresolved {
                        cause,
                        retry: super::status::CleanupRetry::Abandoned,
                    }
                }
            },
            release => break release,
        }
    };
    shared.closed(local, release);
}

async fn close_worker(worker: &ServiceWorker) -> Result<(), CleanupFailure> {
    worker.close().await.map_err(|error| match error {
        CloseError::Failed(error) => CleanupFailure::Catalog(error),
        CloseError::Panicked => CleanupFailure::CatalogPanicked,
        CloseError::Reentrant => CleanupFailure::CatalogReentrant,
    })
}

/// Schedule the catalog's current work. References are read once; the
/// identity runtime still decides whether each identity can activate.
async fn recover_current(catalog: IdentityCatalogClient) -> Result<(), ApiError> {
    for record in catalog.identities().await? {
        let current = match record.desired {
            DesiredState::Enabled => true,
            DesiredState::Paused | DesiredState::Retired => {
                record.pending.is_some() || record.recovery_cleanup.is_some()
            }
        };
        if current {
            catalog.identity(record.reference())?.recover().await?;
        }
    }
    Ok(())
}
