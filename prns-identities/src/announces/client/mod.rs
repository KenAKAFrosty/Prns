//! A client for one identity's announce settings. The application supplies a
//! [`SubmitAnnounceJob`] that runs each request against its
//! [`super::FileAnnounceScheduler`].
use super::{ManualRequest, Settings};
use prns_identities_core::{ApiError, IdentityReference};
use std::sync::Arc;
use tokio::sync::oneshot;

/// What an [`AnnounceJob`] asks for.
#[derive(Clone, Copy, Debug)]
pub enum AnnounceRequest {
    Settings,
    SetSettings(Settings),
    Manual,
}
/// The answer to an [`AnnounceRequest`].
pub enum AnnounceReply {
    Settings(Settings),
    Manual(ManualRequest),
}
/// One announce request for one identity. Dropping the caller's future does
/// not cancel a job that was already submitted.
pub struct AnnounceJob {
    identity: IdentityReference,
    request: AnnounceRequest,
    reply: oneshot::Sender<Result<AnnounceReply, ApiError>>,
}
impl AnnounceJob {
    /// Run `handler` and send its result to the caller.
    pub fn execute(
        self,
        handler: impl FnOnce(IdentityReference, AnnounceRequest) -> Result<AnnounceReply, ApiError>,
    ) {
        let result = handler(self.identity, self.request);
        let _ = self.reply.send(result);
    }
    /// Answer the caller with `error` without running the request.
    pub fn fail(self, error: ApiError) {
        let _ = self.reply.send(Err(error));
    }
}
/// Delivers [`AnnounceJob`]s to the code that owns the scheduler. An error
/// means the job was not accepted.
pub trait SubmitAnnounceJob: Send + Sync {
    fn submit(&self, job: AnnounceJob) -> Result<(), ApiError>;
}

/// Reads and changes one identity's announce settings.
#[derive(Clone)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Object))]
pub struct IdentityAnnounceClient {
    identity: IdentityReference,
    submit: Arc<dyn SubmitAnnounceJob>,
}
impl IdentityAnnounceClient {
    pub fn new(identity: IdentityReference, submit: Arc<dyn SubmitAnnounceJob>) -> Self {
        Self { identity, submit }
    }
    async fn request(&self, request: AnnounceRequest) -> Result<AnnounceReply, ApiError> {
        let (reply, result) = oneshot::channel();
        self.submit.submit(AnnounceJob {
            identity: self.identity,
            request,
            reply,
        })?;
        result.await.map_err(|_| ApiError::WorkerStopped)?
    }
}
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
impl IdentityAnnounceClient {
    pub async fn settings(&self) -> Result<Settings, ApiError> {
        match self.request(AnnounceRequest::Settings).await? {
            AnnounceReply::Settings(settings) => Ok(settings),
            AnnounceReply::Manual(_) => Err(ApiError::WorkerStopped),
        }
    }
    /// Save new settings. This does not announce now or shorten the shared
    /// cooldown. `Interval::Manual` turns off scheduled announces.
    pub async fn set_settings(&self, settings: Settings) -> Result<Settings, ApiError> {
        settings.validate()?;
        match self.request(AnnounceRequest::SetSettings(settings)).await? {
            AnnounceReply::Settings(settings) => Ok(settings),
            AnnounceReply::Manual(_) => Err(ApiError::WorkerStopped),
        }
    }
    /// Ask for an announce. The result says whether the request was queued
    /// or throttled, not whether anything was sent.
    pub async fn announce(&self) -> Result<ManualRequest, ApiError> {
        match self.request(AnnounceRequest::Manual).await? {
            AnnounceReply::Manual(result) => Ok(result),
            AnnounceReply::Settings(_) => Err(ApiError::WorkerStopped),
        }
    }
}

#[cfg(test)]
mod tests;
