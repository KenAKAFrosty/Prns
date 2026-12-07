//! Jobs the runtime submits to the storage worker, beside the identity
//! catalog's own commands. They use the worker's existing queue.
use super::{GroupDriverError, NetworkContext};
use crate::groups::GroupCommand;
use prns_identities::{announces, owned};
use prns_identities_core::{ApiError, IdentityReference};
use std::sync::Arc;
use tokio::sync::oneshot;

pub(crate) type Reply = oneshot::Sender<Result<(), GroupDriverError>>;

// The worker queue reserves room for the largest job inline. Boxing the
// smaller variants would add an allocation to every control job.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ServiceCommand {
    Group(GroupCommand),
    Announce(announces::AnnounceJob),
    Attach(NetworkContext, Reply),
    Detach(Reply),
    /// Run a check against the driver's state on the storage worker.
    #[cfg(all(test, unix))]
    Inspect(Box<dyn FnOnce(&mut super::GroupDriver) + Send>),
}

struct SubmitAnnounce {
    commands: owned::Commands<ServiceCommand>,
}
impl announces::SubmitAnnounceJob for SubmitAnnounce {
    fn submit(&self, job: announces::AnnounceJob) -> Result<(), ApiError> {
        self.commands
            .submit(ServiceCommand::Announce(job))
            .map_err(ApiError::from)
    }
}

pub(crate) fn announcements(
    commands: owned::Commands<ServiceCommand>,
    identity: IdentityReference,
) -> announces::IdentityAnnounceClient {
    announces::IdentityAnnounceClient::new(identity, Arc::new(SubmitAnnounce { commands }))
}
