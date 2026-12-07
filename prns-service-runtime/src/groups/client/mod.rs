//! Group clients that submit jobs to the storage worker.
#[cfg(test)]
mod tests;

use super::{core, groups, network::ServiceCommand, observations, owned, reference, runtime};
use super::{LocalGroupsError, GROUP_SERVICE};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// State shared by every group client of one runtime: the input allowance,
/// the sync progress of attached runners and each identity's commit wake.
/// Create it once and clone it.
#[derive(Clone)]
pub(crate) struct SubmissionState {
    input: groups::InputBudget,
    observations: Arc<observations::Registry>,
    wakes: Arc<CommitWakes>,
}
impl SubmissionState {
    pub(crate) fn new(input: groups::InputBudget) -> Result<Self, LocalGroupsError> {
        Ok(Self {
            input,
            observations: Arc::new(observations::Registry::new()?),
            wakes: Arc::default(),
        })
    }

    pub(crate) fn input_limits(&self) -> groups::ClientLimits {
        self.input.limits()
    }
}

/// One commit wake per identity, shared by its ordinary clients and its
/// runner's client. They submit through different lanes; the shared wake lets
/// a commit through an ordinary client wake the runner at once. An entry lives
/// while a client of that identity does.
#[derive(Default)]
struct CommitWakes(Mutex<Vec<(core::IdentityReference, Weak<groups::CommitWake>)>>);
impl CommitWakes {
    fn get(&self, identity: core::IdentityReference) -> Arc<groups::CommitWake> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|(_, wake)| wake.strong_count() > 0);
        if let Some(wake) = entries
            .iter()
            .filter(|(entry, _)| *entry == identity)
            .find_map(|(_, wake)| wake.upgrade())
        {
            return wake;
        }
        let wake = Arc::new(groups::CommitWake::default());
        entries.push((identity, Arc::downgrade(&wake)));
        wake
    }
}

/// The storage worker's command lane and the shared input allowance. Cloning
/// it never creates another queue or resets the input accounting.
#[derive(Clone)]
pub(crate) struct Submission {
    commands: owned::Commands<ServiceCommand>,
    state: SubmissionState,
}
impl Submission {
    pub(crate) fn new(commands: owned::Commands<ServiceCommand>, state: SubmissionState) -> Self {
        Self { commands, state }
    }

    pub(crate) fn observe_runner(
        &self,
        identity: core::IdentityReference,
        owner: runtime::OwnerToken,
        client: &groups::Client,
    ) -> Result<observations::Registration, groups::Error> {
        self.state
            .observations
            .register(identity, owner, client.synchronization_source())
    }
}

/// One group job and the identity it belongs to. `prns-groups`, not this
/// wrapper, decides which class of permit the job needs.
pub(crate) struct GroupCommand {
    pub identity: core::IdentityReference,
    pub job: groups::Job,
    // The activation a runner captured. Ordinary clients cannot create one or
    // change its owner, service or generation.
    pub(super) network: Option<runtime::NetworkPermit>,
    // Set only for the runner's own client, so a closed lane during shutdown
    // is reported as busy and the runner waits for its stop signal.
    runner_dispatch: Option<owned::DispatchLease>,
}
impl GroupCommand {
    pub(crate) fn reject(self) {
        let stopped_runner = self.runner_dispatch.as_ref().is_some_and(|lease| {
            self.network.is_some_and(|permit| {
                permit.owner() == lease.owner()
                    && permit.service() == GROUP_SERVICE
                    && reference(permit.admission().identity) == self.identity
            }) && !lease.is_open()
        });
        self.job.fail(if stopped_runner {
            // Queued but never run. The runner stops through its own stop
            // signal, so a retry ends there.
            groups::Error::Busy
        } else {
            groups::Error::Unavailable
        });
    }
}

struct Submit {
    submission: Submission,
    identity: core::IdentityReference,
    network: Option<runtime::NetworkPermit>,
    runner_dispatch: Option<owned::DispatchLease>,
    // Keeps the identity's entry in `CommitWakes` alive.
    wake: Arc<groups::CommitWake>,
}
impl Submit {
    fn client(self) -> groups::Client {
        let wake = groups::CommitWake::clone(&self.wake);
        groups::Client::with_commit_wake(Arc::new(self), wake)
    }
}
impl groups::Submit for Submit {
    fn synchronization_progress(
        &self,
        group: prns_groups_store::GroupId,
    ) -> Option<groups::GroupSyncProgress> {
        self.network.is_none().then(|| {
            self.submission
                .state
                .observations
                .snapshot(self.identity, group)
        })
    }

    fn input_budget(&self) -> &groups::InputBudget {
        &self.submission.state.input
    }

    fn submit(&self, job: groups::Job) -> Result<(), groups::Error> {
        self.submission
            .commands
            .submit(ServiceCommand::Group(GroupCommand {
                identity: self.identity,
                job,
                network: self.network,
                runner_dispatch: self.runner_dispatch.clone(),
            }))
            .map_err(|error| match error {
                core::SubmissionFailure::Full => groups::Error::Busy,
                core::SubmissionFailure::Bounds => groups::Error::InvalidInput,
                core::SubmissionFailure::Closed
                    if self
                        .runner_dispatch
                        .as_ref()
                        .is_some_and(|lease| !lease.is_open()) =>
                {
                    // Only the runner's own client gets here, and it stops
                    // through its stop signal.
                    groups::Error::Busy
                }
                core::SubmissionFailure::Closed | core::SubmissionFailure::Reentrant => {
                    groups::Error::Unavailable
                }
            })
    }
}

/// The ordinary group client for one identity. Its commits wake the
/// identity's runner.
pub(crate) fn client(submission: Submission, identity: core::IdentityReference) -> groups::Client {
    let wake = submission.state.wakes.get(identity);
    Submit {
        submission,
        identity,
        network: None,
        runner_dispatch: None,
        wake,
    }
    .client()
}

/// The runner's client, bound to one activation. The worker checks the permit
/// again for every job, and the host scope's fence still applies. It shares
/// the identity's commit wake with the ordinary clients.
pub(crate) fn runner_client(
    submission: Submission,
    identity: core::IdentityReference,
    permit: runtime::NetworkPermit,
    dispatch: owned::DispatchLease,
) -> Result<groups::Client, groups::Error> {
    if dispatch.owner() != permit.owner()
        || permit.service() != GROUP_SERVICE
        || reference(permit.admission().identity) != identity
    {
        return Err(groups::Error::Configuration);
    }
    let wake = submission.state.wakes.get(identity);
    Ok(Submit {
        submission,
        identity,
        network: Some(permit),
        runner_dispatch: Some(dispatch),
        wake,
    }
    .client())
}
