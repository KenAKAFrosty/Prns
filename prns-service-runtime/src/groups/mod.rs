//! Group storage and admission for the identities in the catalog.
//!
//! [`LocalGroups`] keeps one group attachment per identity whose catalog
//! entry lists the group service. Every group job first gets a permit from the
//! identity runtime for the class of work `prns-groups` asks for, and holds it
//! until the job finishes. Local history and recovery stay usable while the
//! identity is paused; the `network` module adds the host endpoints.
mod admission;
mod client;
mod dependencies;
pub(crate) mod network;
mod observations;
mod recovery;
mod schema;

pub(crate) use client::{client, GroupCommand, Submission, SubmissionState};
pub(crate) use schema::SchemaError;

use crate::stores::{StoreError, Stores};
use crate::{MAX_IDENTITIES, SERVICES};
use prns_groups as groups;
use prns_identities::owned;
use prns_identities_core as core;
use prns_identities_runtime as runtime;
use std::{
    num::NonZeroUsize,
    sync::Arc,
    task::{Context, Waker},
};

/// The identity catalog's service ID for groups ("grps"). Group operations
/// that change state need the identity to carry this service
/// (`TransitionTarget::AddService(GROUP_SERVICE)`) and to be enabled.
pub const GROUP_SERVICE: core::ServiceId = core::ServiceId(0x6772_7073);

#[derive(Debug, thiserror::Error)]
pub(crate) enum LocalGroupsError {
    #[error("the group store failed")]
    Store(#[source] StoreError),
    #[error("the group schema is unusable")]
    Schema(#[source] SchemaError),
    #[error("the identity runtime refused the group work")]
    Runtime(#[source] runtime::Fault),
    #[error("service {0:?} is not the group service")]
    UnsupportedService(core::ServiceId),
    #[error("the group service has no network attached")]
    NetworkDetached,
    #[error("the group dependencies are still being read")]
    Observing,
    #[error("could not reserve memory for group attachments")]
    Allocation,
    #[error("reading the group dependencies failed")]
    Observation(#[source] Arc<SchemaError>),
    #[error("every group attachment slot is in use")]
    Capacity,
}
impl From<StoreError> for LocalGroupsError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
impl From<SchemaError> for LocalGroupsError {
    fn from(error: SchemaError) -> Self {
        match error {
            SchemaError::Store(error) => Self::Store(error),
            error => Self::Schema(error),
        }
    }
}
impl From<runtime::Fault> for LocalGroupsError {
    fn from(error: runtime::Fault) -> Self {
        Self::Runtime(error)
    }
}

/// The group limits fixed when the runtime opens. Catalog and archive limits
/// apply to group services initialized from now on; an existing service keeps
/// the limits it was created with.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GroupLimits {
    pub retention: groups::retained::Limits,
    pub catalog: groups::enrollment::CatalogLimits,
    /// Validated namespaces kept in memory per identity. It does not limit how
    /// many groups are stored; an evicted namespace is validated again.
    pub validation_cache_entries: NonZeroUsize,
    #[cfg(feature = "archive")]
    pub archive: crate::GroupArchive,
    /// What the carrier can send, applied to every attachment.
    pub profile_support: groups::ProfileSupport,
}
impl GroupLimits {
    pub(crate) fn validate(self) -> Result<Self, groups::Error> {
        self.retention.validate()?;
        self.catalog.validate().map_err(groups::Error::Enrollment)?;
        #[cfg(feature = "archive")]
        match self.archive {
            crate::GroupArchive::Off => {}
            crate::GroupArchive::Keep(limits) => {
                limits.validate().map_err(groups::Error::Storage)?;
            }
        }
        Ok(self)
    }
}

struct Entry {
    identity: core::IdentityReference,
    quiesced: Option<runtime::OwnerToken>,
    attachment: groups::Attachment,
    // Owns the key use of one carrier effect until it settles. The identity
    // runtime keeps the only mutation registry; the attachment keeps the
    // durable recovery record.
    carrier: Option<admission::PendingCarrier>,
    dirty: bool,
    failure: Option<Arc<SchemaError>>,
    // A dependency scan and its finished result, kept between owner polls.
    scan: Option<groups::DependencyScan>,
    dependencies: Option<groups::Dependencies>,
}

/// The group attachments on the storage worker. Opening a group's history
/// does not use the identity's private key, so it never blocks a pause.
pub(crate) struct LocalGroups {
    // Attachments close before the databases they borrow.
    entries: Vec<Entry>,
    stores: Stores,
    limits: GroupLimits,
    state: SubmissionState,
    wake: Waker,
    next_scan: usize,
    next_recovery: usize,
}
impl LocalGroups {
    pub(crate) fn new(
        stores: Stores,
        limits: GroupLimits,
        wake: Waker,
        state: SubmissionState,
    ) -> Result<Self, LocalGroupsError> {
        let limits = limits
            .validate()
            .map_err(|error| LocalGroupsError::Schema(SchemaError::Group(error)))?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(MAX_IDENTITIES)
            .map_err(|_| LocalGroupsError::Allocation)?;
        Ok(Self {
            entries,
            stores,
            limits,
            state,
            wake,
            next_scan: 0,
            next_recovery: 0,
        })
    }

    pub(crate) fn submission(
        &self,
        commands: owned::Commands<network::ServiceCommand>,
    ) -> Submission {
        Submission::new(commands, self.state.clone())
    }

    pub(crate) fn submission_state(&self) -> &SubmissionState {
        &self.state
    }

    pub(crate) fn stores_root(&self) -> &std::path::Path {
        self.stores.root()
    }

    /// Open and validate the group schema of an identity whose catalog entry
    /// lists the group service.
    pub(crate) fn attach(
        &mut self,
        identity: core::IdentityReference,
    ) -> Result<(), LocalGroupsError> {
        if self.entries.iter().any(|entry| entry.identity == identity) {
            return Ok(());
        }
        if self.entries.len() == MAX_IDENTITIES {
            return Err(LocalGroupsError::Capacity);
        }
        let database = self.stores.database_handle(identity)?;
        schema::validate(&database, hash(identity))?;
        let mut attachment = groups::Attachment::open_cached(
            database.clone(),
            hash(identity),
            self.limits.validation_cache_entries,
        )
        .map_err(SchemaError::Group)?;
        attachment
            .set_profile_support(&database, self.limits.profile_support)
            .map_err(SchemaError::Group)?;
        self.entries.push(Entry {
            identity,
            attachment,
            carrier: None,
            quiesced: None,
            dirty: true,
            failure: None,
            scan: None,
            dependencies: None,
        });
        self.wake.wake_by_ref();
        Ok(())
    }

    fn invalidate(&mut self, identity: core::IdentityReference) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.identity == identity)
        {
            entry.dirty = true;
            entry.failure = None;
            self.wake.wake_by_ref();
        }
    }

    pub(crate) fn initialize_service(
        &mut self,
        ticket: core::EffectTicket,
        identity: core::IdentityGuard,
        service: core::ServiceId,
    ) -> Result<core::InitializedService, LocalGroupsError> {
        if service != GROUP_SERVICE {
            return Err(LocalGroupsError::UnsupportedService(service));
        }
        let reference = reference(identity);
        let local = hash(reference);
        let limits = self.limits;
        self.stores.prepare(
            reference,
            |write| schema::initialize(write, local, limits),
            |database| schema::reconcile(database, local, limits),
        )?;
        self.attach(reference)?;
        Ok(core::InitializedService {
            ticket,
            service: GROUP_SERVICE,
        })
    }

    pub(crate) fn dependencies(
        &mut self,
        identity: core::IdentityReference,
        services: core::ServiceSet<SERVICES>,
    ) -> Result<core::DependencyReport<SERVICES>, LocalGroupsError> {
        let mut report = core::DependencyReport::empty();
        for (slot, service) in report.entries.iter_mut().zip(services.iter()) {
            if service != GROUP_SERVICE {
                return Err(LocalGroupsError::UnsupportedService(service));
            }
            *slot = Some(self.current_dependency(identity)?);
        }
        Ok(report)
    }

    pub(crate) fn release_identity(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<
        runtime::Progress<runtime::Evidence<runtime::ReleasedIdentity<SERVICES>>>,
        LocalGroupsError,
    > {
        let dependency = match self.released_dependency(scope) {
            Ok(value) => value,
            Err(LocalGroupsError::Observing) => return Ok(runtime::Progress::Pending),
            Err(error) => return Err(error),
        };
        let mut report = core::DependencyReport::empty();
        if let Some(value) = dependency {
            *report
                .entries
                .first_mut()
                .ok_or(LocalGroupsError::Capacity)? = Some(value);
        }
        Ok(runtime::Progress::Complete(runtime::Evidence {
            scope,
            value: runtime::ReleasedIdentity {
                owned_reservations_released: true,
                shared_owners_preserved: true,
                report,
            },
        }))
    }

    pub(crate) fn command(&mut self, command: GroupCommand, authority: &mut dyn owned::Admission) {
        // Every job from a runner belongs to the activation it captured, even a
        // read. Pending carrier recovery runs through `poll_recovery` instead.
        if let Some(network) = command.network {
            if network.service() != GROUP_SERVICE
                || reference(network.admission().identity) != command.identity
            {
                command.job.fail(groups::Error::Configuration);
                return;
            }
            if let Err(error) = authority.validate_network(network) {
                command.job.fail(admission::map_error(error));
                return;
            }
        }
        // Check the reference before opening history. This grants no dispatch;
        // the group manager asks for its own permit.
        let binding = match authority.acquire(command.identity, owned::Access::History) {
            Ok(permit) => permit,
            Err(error) => {
                command.job.fail(admission::map_error(error));
                return;
            }
        };
        if authority
            .settle(binding, runtime::Settlement::Rejected)
            .is_err()
        {
            command.job.fail(groups::Error::Unavailable);
            return;
        }
        if self.attach(command.identity).is_err() {
            command.job.fail(groups::Error::Unavailable);
            return;
        }
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.identity == command.identity)
        else {
            command.job.fail(groups::Error::Unavailable);
            return;
        };
        let mut job = Some(command.job);
        let result: Result<(), SchemaError> =
            self.stores.with_existing(command.identity, |database| {
                let mut manager =
                    groups::GroupManager::open_attached(database, &mut entry.attachment)
                        .map_err(SchemaError::Group)?;
                if let Some(job) = job.take() {
                    manager.execute_authorized(
                        job,
                        &mut admission::Gate {
                            identity: command.identity,
                            admission: authority,
                            network: command.network,
                            pending: &mut entry.carrier,
                        },
                    );
                }
                Ok(())
            });
        if result.is_err() {
            if let Some(job) = job {
                job.fail(groups::Error::Unavailable);
            }
        }
        // A failed commit can still have changed durable state, so read the
        // dependencies again. This never turns the error into success.
        self.invalidate(command.identity);
    }
}

fn hash(reference: core::IdentityReference) -> groups::IdentityHash {
    groups::IdentityHash::new(*reference.public_hash.as_bytes())
}

pub(crate) fn reference(guard: core::IdentityGuard) -> core::IdentityReference {
    core::IdentityReference {
        id: guard.id,
        public_hash: guard.public_hash,
    }
}
