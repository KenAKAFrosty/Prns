//! Starting and stopping one host for the storage worker.
use super::error::NetworkError;
use super::options::NetworkStart;
#[cfg(feature = "connections")]
use super::options::SavedConnections;
#[cfg(feature = "connections")]
use super::state::Binding;
use super::state::{Published, Release, Shared};
use super::status::{CleanupRetry, NetworkGeneration};
use crate::groups::network::{GroupDriverError, NetworkContext, Router, ServiceCommand};
use crate::worker::ServiceWorker;
use crate::GroupServiceError;
#[cfg(feature = "connections")]
use prns_host_runtime::connections::HostBinding;
use prns_host_runtime::owner::{OwnedSession, SessionError};
use prns_identities_core::{ApiError, RuntimeFailure, SubmissionFailure};
use std::{sync::Arc, time::Duration};
use tokio::{runtime::Handle, sync::oneshot};

/// First wait after the storage worker refused a control job as busy.
const RETRY_FIRST_WAIT: Duration = Duration::from_millis(10);
/// Longest wait between attempts.
const RETRY_MAX_WAIT: Duration = Duration::from_secs(1);
/// How long the storage worker may stay busy before the change fails.
const RETRY_DEADLINE: Duration = Duration::from_secs(30);

/// Whether the runtime can still reach the host it started.
enum Ownership {
    Held,
    /// The host's start had no answer. Nothing the runtime holds can stop it.
    Unknown(Arc<NetworkError>),
}

/// The host of the current generation and what is bound to it.
pub(super) struct Network {
    executor: Handle,
    host: Option<Arc<OwnedSession>>,
    ownership: Ownership,
    #[cfg(feature = "connections")]
    connections: SavedConnections,
    #[cfg(feature = "connections")]
    binding: Option<HostBinding>,
}

/// A bounded retry of a worker job that the worker refused as busy.
struct Backoff {
    wait: Duration,
    deadline: tokio::time::Instant,
}
impl Backoff {
    fn new() -> Self {
        Self {
            wait: RETRY_FIRST_WAIT,
            deadline: tokio::time::Instant::now() + RETRY_DEADLINE,
        }
    }

    async fn pause(&mut self) -> Result<(), NetworkError> {
        if tokio::time::Instant::now() >= self.deadline {
            return Err(NetworkError::WorkerBusy);
        }
        tokio::time::sleep(self.wait).await;
        self.wait = (self.wait * 2).min(RETRY_MAX_WAIT);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Transition {
    Suspend,
    Resume,
}

async fn control(worker: &ServiceWorker, transition: Transition) -> Result<(), NetworkError> {
    let mut backoff = Backoff::new();
    loop {
        let control = worker.runtime_control();
        let result = match transition {
            Transition::Suspend => control.suspend().await,
            Transition::Resume => control.resume().await,
        };
        match result {
            Err(ApiError::Runtime {
                reason: RuntimeFailure::Busy,
            })
            | Err(ApiError::Submission {
                reason: SubmissionFailure::Full,
            }) => backoff.pause().await?,
            Ok(()) => return Ok(()),
            Err(error) => {
                return Err(match transition {
                    Transition::Suspend => NetworkError::Suspend(error),
                    Transition::Resume => NetworkError::Resume(error),
                })
            }
        }
    }
}

/// Hold identity activation while no host is attached.
pub(super) async fn suspend(worker: &ServiceWorker) -> Result<(), NetworkError> {
    control(worker, Transition::Suspend).await
}

#[derive(Clone, Copy)]
enum Attachment {
    Attach,
    Detach,
}

async fn submit(
    worker: &ServiceWorker,
    attachment: Attachment,
    context: &Option<NetworkContext>,
) -> Result<(), NetworkError> {
    let mut backoff = Backoff::new();
    loop {
        let (reply, result) = oneshot::channel();
        let command = match (attachment, context) {
            (Attachment::Attach, Some(context)) => ServiceCommand::Attach(context.clone(), reply),
            (Attachment::Attach, None) | (Attachment::Detach, _) => ServiceCommand::Detach(reply),
        };
        match worker.commands().submit(command) {
            Ok(()) => {
                let failed = |error: GroupDriverError| {
                    let error = GroupServiceError::from(error);
                    match attachment {
                        Attachment::Attach => NetworkError::Attach(error),
                        Attachment::Detach => NetworkError::Detach(error),
                    }
                };
                return result
                    .await
                    .map_err(|_| NetworkError::WorkerStopped)?
                    .map_err(failed);
            }
            Err(SubmissionFailure::Full) => backoff.pause().await?,
            Err(
                SubmissionFailure::Closed
                | SubmissionFailure::Reentrant
                | SubmissionFailure::Bounds,
            ) => return Err(NetworkError::WorkerStopped),
        }
    }
}

impl Network {
    pub(super) fn new(
        executor: Handle,
        #[cfg(feature = "connections")] connections: SavedConnections,
    ) -> Self {
        Self {
            executor,
            host: None,
            ownership: Ownership::Held,
            #[cfg(feature = "connections")]
            connections,
            #[cfg(feature = "connections")]
            binding: None,
        }
    }

    /// Start a host, bind the saved connections, attach the group service and
    /// resume activation. On error the caller stops what was started.
    pub(super) async fn start(
        &mut self,
        shared: &Shared,
        worker: &ServiceWorker,
        generation: NetworkGeneration,
        start: NetworkStart,
    ) -> Result<Published, NetworkError> {
        let NetworkStart {
            host: config,
            mut embedding,
        } = start;
        let router = Router::new().map_err(|error| {
            NetworkError::Attach(GroupServiceError::from(GroupDriverError::Network(error)))
        })?;
        router.install(&mut embedding);
        let host = match OwnedSession::open_with_embedding(config, embedding).await {
            Ok(host) => host,
            Err(error @ (SessionError::Busy | SessionError::Start(_))) => {
                return Err(NetworkError::HostStart(error))
            }
            Err(
                error @ (SessionError::Stopped
                | SessionError::Stop(_)
                | SessionError::LifecycleUnavailable
                | SessionError::RestrictedCapability
                | SessionError::Snapshot(_)),
            ) => {
                let cause = Arc::new(NetworkError::HostOwnershipUnknown(error.clone()));
                self.ownership = Ownership::Unknown(cause);
                return Err(NetworkError::HostOwnershipUnknown(error));
            }
        };
        self.host = Some(host.clone());
        shared.still_starting(generation)?;
        #[cfg(feature = "connections")]
        let binding = match &self.connections {
            SavedConnections::Off => Binding::Off,
            SavedConnections::Bind(profiles) => {
                let binding = profiles
                    .bind(&host)
                    .await
                    .map_err(NetworkError::ConnectionsBind)?;
                let client = binding.client();
                self.binding = Some(binding);
                shared.still_starting(generation)?;
                Binding::Bound(client)
            }
        };
        let context = NetworkContext::attach(host.client(), self.executor.clone(), router)
            .map_err(|error| {
                NetworkError::Attach(GroupServiceError::from(GroupDriverError::Network(error)))
            })?;
        submit(worker, Attachment::Attach, &Some(context)).await?;
        shared.still_starting(generation)?;
        control(worker, Transition::Resume).await?;
        Ok(Published {
            host: host.client_scope(),
            #[cfg(feature = "connections")]
            binding,
        })
    }

    /// Suspend activation, detach the group service and stop the host.
    pub(super) async fn stop(&mut self, worker: &ServiceWorker) -> Release {
        if let Ownership::Unknown(cause) = &self.ownership {
            return Release::Unresolved {
                cause: cause.clone(),
                retry: CleanupRetry::Abandoned,
            };
        }
        if let Err(error) = control(worker, Transition::Suspend).await {
            return Release::Unresolved {
                cause: Arc::new(error),
                retry: CleanupRetry::Available,
            };
        }
        if let Err(error) = submit(worker, Attachment::Detach, &None).await {
            return Release::Unresolved {
                cause: Arc::new(error),
                retry: CleanupRetry::Available,
            };
        }
        self.release_host().await
    }

    /// Deny new connection reconciliation while the storage worker drains.
    pub(super) fn fence(&self) {
        #[cfg(feature = "connections")]
        if let Some(binding) = &self.binding {
            binding.fence();
        }
    }

    /// Unbind the saved connections and stop the host.
    pub(super) async fn release_host(&mut self) -> Release {
        if let Ownership::Unknown(cause) = &self.ownership {
            return Release::Unresolved {
                cause: cause.clone(),
                retry: CleanupRetry::Abandoned,
            };
        }
        #[cfg(feature = "connections")]
        if let Some(binding) = &self.binding {
            binding.fence();
            if let Err(error) = binding.close().await {
                return Release::Unresolved {
                    cause: Arc::new(NetworkError::ConnectionsUnbind(error)),
                    retry: CleanupRetry::Available,
                };
            }
            self.binding = None;
        }
        let Some(host) = self.host.take() else {
            return Release::Complete;
        };
        match host.stop().await {
            Ok(()) => Release::Complete,
            // The host's thread was joined; it reported an error as it stopped.
            Err(error @ SessionError::Stop(_)) => {
                Release::Failed(Arc::new(NetworkError::HostStop(error)))
            }
            Err(
                error @ (SessionError::Busy
                | SessionError::Stopped
                | SessionError::Start(_)
                | SessionError::LifecycleUnavailable
                | SessionError::RestrictedCapability
                | SessionError::Snapshot(_)),
            ) => {
                let cause = Arc::new(NetworkError::HostStop(error));
                self.ownership = Ownership::Unknown(cause.clone());
                Release::Unresolved {
                    cause,
                    retry: CleanupRetry::Abandoned,
                }
            }
        }
    }
}
