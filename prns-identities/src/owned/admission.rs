//! Admission checks that a driver command runs inside its handler, against
//! the owner's live catalog and runtime state.
use super::driver::{CatalogKeyLease, Driver, Key};
use crate::IdentityStore;
use prns_identities_core as core;
use prns_identities_runtime::{self as runtime, Authority};
use std::sync::Arc;

/// The kind of work a driver command wants to do with an identity. The driver
/// derives it from its own command; no client or foreign API can pass it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Read stored history. Allowed for retired identities too.
    History,
    /// Finish work that an earlier admission already started; the driver
    /// checks its own record of that work.
    Recovery,
    /// Change private local state. Grants no network work.
    LocalMutation,
    /// Change state of one of the identity's services, identified by
    /// `operation` so the runtime can track it until it is settled.
    ServiceMutation {
        service: core::ServiceId,
        operation: runtime::MutationId,
    },
}

#[derive(Debug)]
pub enum AdmissionError {
    Store(crate::Error),
    Authority(core::Fault),
    Runtime(runtime::Fault),
}
impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(f, "admission could not check the store: {error}"),
            Self::Authority(fault) => write!(f, "the identity catalog refused admission: {fault}"),
            Self::Runtime(fault) => write!(f, "the identity runtime refused admission: {fault}"),
        }
    }
}
impl std::error::Error for AdmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Authority(fault) => Some(fault),
            Self::Runtime(fault) => Some(fault),
        }
    }
}

/// The result of a successful admission. A service mutation permit also holds
/// the identity's key. Dropping a permit releases the key but does not settle
/// the mutation; call `settle` with what actually happened.
#[must_use = "settle an admitted mutation with what actually happened"]
pub struct Permit {
    guard: core::AdmissionGuard,
    mutation: Option<runtime::MutationLease>,
    _key: Option<CatalogKeyLease>,
}

/// What `Driver::poll_recovery` may do: check and settle permits the driver
/// already holds. It cannot admit new work.
pub trait RecoveryAdmission {
    fn validate_existing(
        &mut self,
        identity: core::IdentityReference,
        service: core::ServiceId,
        operation: runtime::MutationId,
        permit: &Permit,
    ) -> Result<(), AdmissionError>;
    /// Settle the permit in `permit` and take it out. On error the permit
    /// stays in place.
    fn settle_existing(
        &mut self,
        permit: &mut Option<Permit>,
        settlement: runtime::Settlement,
    ) -> Result<(), AdmissionError>;
}

/// Passed to `CommandHandler::command`. It borrows the owner's catalog and
/// runtime state for the duration of the call, so every check and every
/// storage write must finish before the handler returns.
pub trait Admission: RecoveryAdmission {
    fn acquire(
        &mut self,
        identity: core::IdentityReference,
        access: Access,
    ) -> Result<Permit, AdmissionError>;
    fn settle(
        &mut self,
        permit: Permit,
        settlement: runtime::Settlement,
    ) -> Result<(), AdmissionError>;
    /// Check that a network permit from `Driver::dispatch_opened` still
    /// belongs to the running activation.
    fn validate_network(&mut self, permit: runtime::NetworkPermit) -> Result<(), AdmissionError>;
    /// Admit a service mutation under a network permit from
    /// `Driver::dispatch_opened`.
    fn acquire_network(
        &mut self,
        permit: runtime::NetworkPermit,
        operation: runtime::MutationId,
    ) -> Result<Permit, AdmissionError>;
}

pub(super) struct Gate<
    'a,
    'buffers,
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
    const LEASES: usize,
> {
    pub store: &'a IdentityStore<IDENTITIES, OPERATIONS, SERVICES>,
    pub coordinator: &'a core::Coordinator<'buffers, IDENTITIES, OPERATIONS, SERVICES>,
    pub state: &'a mut runtime::RuntimeState<IDENTITIES, SERVICES, LEASES>,
    pub key: &'a dyn Fn(core::IdentityReference) -> Option<Arc<Key>>,
}
impl<
        const IDENTITIES: usize,
        const OPERATIONS: usize,
        const SERVICES: usize,
        const LEASES: usize,
    > Admission for Gate<'_, '_, IDENTITIES, OPERATIONS, SERVICES, LEASES>
{
    fn acquire(
        &mut self,
        identity: core::IdentityReference,
        access: Access,
    ) -> Result<Permit, AdmissionError> {
        self.store
            .validate_owner(self.coordinator)
            .map_err(AdmissionError::Store)?;
        let class = match access {
            Access::History => core::AdmissionClass::History,
            Access::Recovery => core::AdmissionClass::Recovery,
            Access::LocalMutation => core::AdmissionClass::LocalMutation,
            Access::ServiceMutation { .. } => core::AdmissionClass::ServiceMutation,
        };
        let guard = self
            .coordinator
            .admit(identity.id, identity.public_hash, class)
            .map_err(AdmissionError::Authority)?;
        let authority = self.store.runtime_authority(self.coordinator);
        authority
            .validate_admission(guard)
            .map_err(AdmissionError::Runtime)?;
        let (mutation, key) = if let Access::ServiceMutation { service, operation } = access {
            let key = (self.key)(identity)
                .ok_or(AdmissionError::Runtime(runtime::Fault::StorageNotReady))?;
            let mutation = runtime::Controller::new(self.state)
                .admit_mutation(&authority, guard, service, operation)
                .map_err(AdmissionError::Runtime)?;
            (Some(mutation), Some(CatalogKeyLease::new(key)))
        } else {
            (None, None)
        };
        Ok(Permit {
            guard,
            mutation,
            _key: key,
        })
    }
    fn validate_network(&mut self, permit: runtime::NetworkPermit) -> Result<(), AdmissionError> {
        self.store
            .validate_owner(self.coordinator)
            .map_err(AdmissionError::Store)?;
        runtime::Controller::new(self.state)
            .validate_network(&self.store.runtime_authority(self.coordinator), permit)
            .map_err(AdmissionError::Runtime)
    }
    fn acquire_network(
        &mut self,
        permit: runtime::NetworkPermit,
        operation: runtime::MutationId,
    ) -> Result<Permit, AdmissionError> {
        self.validate_network(permit)?;
        let guard = permit.admission();
        let identity = core::IdentityReference {
            id: guard.identity.id,
            public_hash: guard.identity.public_hash,
        };
        let key =
            (self.key)(identity).ok_or(AdmissionError::Runtime(runtime::Fault::StorageNotReady))?;
        let mutation = runtime::Controller::new(self.state)
            .admit_mutation(
                &self.store.runtime_authority(self.coordinator),
                guard,
                permit.service(),
                operation,
            )
            .map_err(AdmissionError::Runtime)?;
        Ok(Permit {
            guard,
            mutation: Some(mutation),
            _key: Some(CatalogKeyLease::new(key)),
        })
    }
    fn settle(
        &mut self,
        permit: Permit,
        settlement: runtime::Settlement,
    ) -> Result<(), AdmissionError> {
        if let Some(mutation) = permit.mutation {
            runtime::Controller::new(self.state)
                .complete_mutation(mutation, settlement)
                .map_err(AdmissionError::Runtime)?;
        } else {
            self.store
                .runtime_authority(self.coordinator)
                .validate_admission(permit.guard)
                .map_err(AdmissionError::Runtime)?;
        }
        Ok(())
    }
}

impl<
        const IDENTITIES: usize,
        const OPERATIONS: usize,
        const SERVICES: usize,
        const LEASES: usize,
    > RecoveryAdmission for Gate<'_, '_, IDENTITIES, OPERATIONS, SERVICES, LEASES>
{
    fn validate_existing(
        &mut self,
        identity: core::IdentityReference,
        service: core::ServiceId,
        operation: runtime::MutationId,
        permit: &Permit,
    ) -> Result<(), AdmissionError> {
        self.store
            .validate_owner(self.coordinator)
            .map_err(AdmissionError::Store)?;
        let recovery = self
            .coordinator
            .admit(
                identity.id,
                identity.public_hash,
                core::AdmissionClass::Recovery,
            )
            .map_err(AdmissionError::Authority)?;
        let original = permit
            .mutation
            .ok_or(AdmissionError::Runtime(runtime::Fault::InvalidAdmission))?;
        let existing = runtime::Controller::new(self.state)
            .mutation_for_recovery(
                &self.store.runtime_authority(self.coordinator),
                recovery,
                original.owner(),
                service,
                operation,
            )
            .map_err(AdmissionError::Runtime)?;
        if existing != original {
            return Err(AdmissionError::Runtime(runtime::Fault::StaleLease));
        }
        Ok(())
    }
    fn settle_existing(
        &mut self,
        slot: &mut Option<Permit>,
        settlement: runtime::Settlement,
    ) -> Result<(), AdmissionError> {
        let permit = slot
            .as_ref()
            .ok_or(AdmissionError::Runtime(runtime::Fault::StaleLease))?;
        let mutation = permit
            .mutation
            .ok_or(AdmissionError::Runtime(runtime::Fault::InvalidAdmission))?;
        runtime::Controller::new(self.state)
            .complete_mutation(mutation, settlement)
            .map_err(AdmissionError::Runtime)?;
        drop(slot.take());
        Ok(())
    }
}

/// Runs a driver's own commands of type `J` on the owner's worker. The handler
/// replies through the command itself and must not block.
pub trait CommandHandler<const SERVICES: usize, J>: Driver<SERVICES> {
    fn command(&mut self, job: J, admission: &mut dyn Admission);
    /// Called instead of `command` for a queued command when the owner closes
    /// before running it.
    fn reject(job: J);
}
impl<const SERVICES: usize, D: Driver<SERVICES>> CommandHandler<SERVICES, std::convert::Infallible>
    for D
{
    fn command(&mut self, job: std::convert::Infallible, _: &mut dyn Admission) {
        match job {}
    }
    fn reject(job: std::convert::Infallible) {
        match job {}
    }
}
