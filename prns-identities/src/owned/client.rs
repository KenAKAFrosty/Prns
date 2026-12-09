//! The owner's queue item and the submitters built on it. Identity requests
//! go through `crate::api::IdentityCatalogClient`.
use crate::api::{IdentityCatalogClient, IdentityJob, SubmitIdentityJob};
use prns_identities_core::{ApiError, RuntimeFailure, SubmissionFailure};
use prns_storage::{Client, ControlClient, SubmitError};
use std::sync::Arc;
use tokio::sync::oneshot;

/// One item on the owner's queue: an identity request, a driver command of
/// type `J`, or a runtime control request.
pub struct OwnerJob<J = std::convert::Infallible> {
    pub(super) command: Command<J>,
}
// The queue capacity already bounds these items; boxing the identity variant
// would add an allocation to every identity request.
#[allow(clippy::large_enum_variant)]
pub(super) enum Command<J> {
    Identity(IdentityJob),
    Extension(J),
    Runtime(RuntimeCommand),
}
struct Lane<J> {
    lane: Client<OwnerJob<J>>,
    control: ControlClient<OwnerJob<J>>,
}
fn rejection<J>(error: SubmitError<J>) -> SubmissionFailure {
    match error {
        SubmitError::Full(_) => SubmissionFailure::Full,
        SubmitError::Closed(_) => SubmissionFailure::Closed,
        SubmitError::Reentrant(_) => SubmissionFailure::Reentrant,
    }
}
impl<J: Send + 'static> SubmitIdentityJob for Lane<J> {
    fn submit(&self, identity: IdentityJob) -> Result<(), SubmissionFailure> {
        let control = identity.uses_control_lane();
        let job = OwnerJob {
            command: Command::Identity(identity),
        };
        if control {
            self.control.try_submit(job)
        } else {
            self.lane.try_submit(job)
        }
        .map_err(rejection)
    }
}
impl IdentityCatalogClient {
    /// A client for an owner's queue. `lane` carries ordinary requests and
    /// `control` the stopping transitions, which must not wait behind a full
    /// queue. The capacities must be the owner's `OPERATIONS` and `SERVICES`.
    pub fn from_lane<J: Send + 'static>(
        lane: Client<OwnerJob<J>>,
        control: ControlClient<OwnerJob<J>>,
        operation_capacity: usize,
        service_capacity: usize,
    ) -> Self {
        Self::new(
            Arc::new(Lane { lane, control }),
            operation_capacity,
            service_capacity,
        )
    }
}

/// Submits the driver's own commands of type `J`. The driver decides what
/// access each command needs; callers cannot choose it.
pub struct Commands<J> {
    lane: Client<OwnerJob<J>>,
}
impl<J> Clone for Commands<J> {
    fn clone(&self) -> Self {
        Self {
            lane: self.lane.clone(),
        }
    }
}
impl<J> Commands<J> {
    pub fn from_lane(lane: Client<OwnerJob<J>>) -> Self {
        Self { lane }
    }
    pub fn submit(&self, job: J) -> Result<(), SubmissionFailure> {
        self.lane
            .try_submit(OwnerJob {
                command: Command::Extension(job),
            })
            .map_err(rejection)
    }
}

/// Suspends and resumes the owner's runtime. Suspending drains every active
/// effect without changing whether an identity is saved as enabled or paused.
pub struct RuntimeControl<J> {
    lane: ControlClient<OwnerJob<J>>,
}
impl<J> Clone for RuntimeControl<J> {
    fn clone(&self) -> Self {
        Self {
            lane: self.lane.clone(),
        }
    }
}
pub(super) enum RuntimeCommand {
    Suspend(oneshot::Sender<Result<(), ApiError>>),
    Resume(oneshot::Sender<Result<(), ApiError>>),
}
impl<J: Send + 'static> RuntimeControl<J> {
    pub fn from_lane(lane: ControlClient<OwnerJob<J>>) -> Self {
        Self { lane }
    }
    async fn request(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<(), ApiError>>) -> RuntimeCommand,
    ) -> Result<(), ApiError> {
        let (send, recv) = oneshot::channel();
        self.lane
            .try_submit(OwnerJob {
                command: Command::Runtime(make(send)),
            })
            .map_err(|error| match rejection(error) {
                SubmissionFailure::Full => ApiError::Runtime {
                    reason: RuntimeFailure::Busy,
                },
                SubmissionFailure::Reentrant => ApiError::Submission {
                    reason: SubmissionFailure::Reentrant,
                },
                SubmissionFailure::Closed => ApiError::Closing,
                SubmissionFailure::Bounds => ApiError::InvalidOptions,
            })?;
        recv.await.unwrap_or(Err(ApiError::WorkerStopped))
    }
    /// Drain every active effect. Dropping the returned future after it was
    /// first polled does not cancel the drain.
    pub async fn suspend(&self) -> Result<(), ApiError> {
        self.request(RuntimeCommand::Suspend).await
    }
    /// Accept runtime work again after a finished suspension. Identities stay
    /// inactive until `IdentityClient::recover` is called for each.
    pub async fn resume(&self) -> Result<(), ApiError> {
        self.request(RuntimeCommand::Resume).await
    }
}
