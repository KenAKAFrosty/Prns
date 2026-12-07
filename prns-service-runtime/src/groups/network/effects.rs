//! Host effects that run as tasks on the runtime's executor.
use super::{HostServiceScopeError, NetworkContext};
use prns_host_runtime::service_registration::ServiceLifecycleError;
use prns_identities_runtime::OwnerToken;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context as TaskContext, Poll, Waker},
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum EffectFailure {
    #[error("the host service scope refused the effect: {0:?}")]
    Scope(HostServiceScopeError),
    #[error("the host endpoint failed: {0:?}")]
    Service(ServiceLifecycleError),
    #[error("the group runner failed")]
    Group(#[source] prns_groups::Error),
    #[cfg(feature = "contact-card")]
    #[error("the contact card could not be made")]
    Contact(#[source] prns_identities::contact_card::IssueError),
    #[cfg(feature = "contact-card")]
    #[error("the contact card does not fit in announce data")]
    CardTooLarge,
    #[cfg(feature = "contact-card")]
    #[error("the host refused the announce data: {0:?}")]
    AnnounceData(prns_runtime::runtime::SetRegisteredAnnounceAppDataError),
    #[cfg(feature = "contact-card")]
    #[error("the host stayed busy until the contact card deadline")]
    PublicationTimedOut,
    #[error("a group destination asked for receive state")]
    UnexpectedReceiveState,
    #[error("a paused endpoint did not drain before the deadline")]
    DrainTimedOut,
    #[error("the host registered a different destination")]
    WrongDestination,
    #[error("the effect task was cancelled")]
    TaskCancelled,
    #[error("the effect task panicked")]
    TaskPanicked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    Registration,
    Runner,
    Retirement,
    #[cfg(feature = "contact-card")]
    ContactPublication,
}

// Tests read the latest failure from outside the storage worker. The
// runtime itself reports effect failures through the identity catalog.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug)]
pub(crate) struct EffectDiagnostic {
    pub owner: OwnerToken,
    pub effect: Effect,
    pub error: Arc<EffectFailure>,
}

/// The latest failed effect. A failure does not prove the effect drained, and
/// reading it never changes the identity's lifecycle.
#[derive(Clone, Default)]
pub(crate) struct EffectDiagnostics(Arc<Mutex<Option<EffectDiagnostic>>>);
impl EffectDiagnostics {
    #[cfg(test)]
    pub(crate) fn latest(&self) -> Option<EffectDiagnostic> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn publish(&self, value: EffectDiagnostic) {
        let old = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(value);
        drop(old);
    }
}

/// One spawned attempt and its first result. Polling never restarts it; the
/// driver decides whether to retry with the same endpoint tokens.
pub(crate) struct Task {
    owner: OwnerToken,
    effect: Effect,
    diagnostics: EffectDiagnostics,
    future: Option<tokio::task::JoinHandle<Result<(), EffectFailure>>>,
    result: Option<Result<(), Arc<EffectFailure>>>,
}
impl Task {
    pub(crate) fn spawn(
        context: &NetworkContext,
        owner: OwnerToken,
        effect: Effect,
        future: impl Future<Output = Result<(), EffectFailure>> + Send + 'static,
    ) -> Self {
        Self {
            owner,
            effect,
            diagnostics: context.diagnostics(),
            future: Some(context.executor().spawn(future)),
            result: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn completion_probe(&self) -> Option<tokio::task::AbortHandle> {
        self.future
            .as_ref()
            .map(tokio::task::JoinHandle::abort_handle)
    }

    pub(crate) fn poll(&mut self, wake: &Waker) -> Option<Result<(), Arc<EffectFailure>>> {
        if self.result.is_none() {
            let future = self.future.as_mut()?;
            let result = match Pin::new(future).poll(&mut TaskContext::from_waker(wake)) {
                Poll::Pending => return None,
                Poll::Ready(Ok(result)) => result,
                Poll::Ready(Err(error)) if error.is_panic() => Err(EffectFailure::TaskPanicked),
                Poll::Ready(Err(_)) => Err(EffectFailure::TaskCancelled),
            };
            let result = result.map_err(Arc::new);
            if let Err(error) = &result {
                self.diagnostics.publish(EffectDiagnostic {
                    owner: self.owner,
                    effect: self.effect,
                    error: error.clone(),
                });
            }
            self.future = None;
            self.result = Some(result);
        }
        self.result.clone()
    }
}
