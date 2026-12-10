//! Maps the group service's admission questions onto identity permits.
use super::{core, groups, owned, reference, runtime, GROUP_SERVICE};

const MUTATION_TAG: &[u8] = b"prns-service-runtime/groups/mutation/v1";
const CARRIER_TAG: &[u8] = b"prns-service-runtime/groups/carrier/v1";
const MUTATION_ID_BYTES: usize = 16;

pub(super) struct PendingCarrier {
    effect: groups::admission::CarrierEffectId,
    // Cleared only when the effect settles. A failed check, a failed
    // settlement or a panic leaves the key use with the entry.
    permit: Option<owned::Permit>,
}

pub(super) struct Gate<'a> {
    pub identity: core::IdentityReference,
    pub admission: &'a mut dyn owned::Admission,
    pub network: Option<runtime::NetworkPermit>,
    pub pending: &'a mut Option<PendingCarrier>,
}

/// A mutation ID derived from a caller request ID. It only pairs one live
/// mutation permit with its request; the group store keeps the full ID.
fn mutation_id(tag: &[u8], bytes: &[u8]) -> runtime::MutationId {
    let digest = prns_core::crypto::sha256_chunks(&[tag, bytes]);
    let mut operation = [0; MUTATION_ID_BYTES];
    operation.copy_from_slice(&digest[..MUTATION_ID_BYTES]);
    runtime::MutationId(operation)
}

fn carrier_operation(effect: groups::admission::CarrierEffectId) -> runtime::MutationId {
    mutation_id(CARRIER_TAG, effect.as_bytes())
}

impl groups::admission::Authorization for Gate<'_> {
    type Permit = owned::Permit;
    fn acquire(
        &mut self,
        access: groups::admission::Access,
    ) -> Result<Self::Permit, groups::Error> {
        if self.pending.is_some() && access != groups::admission::Access::History {
            return Err(groups::Error::Busy);
        }
        let access = match access {
            groups::admission::Access::History => owned::Access::History,
            groups::admission::Access::Recovery => owned::Access::Recovery,
            groups::admission::Access::LocalMutation => owned::Access::LocalMutation,
            groups::admission::Access::ServiceMutation { request } => {
                owned::Access::ServiceMutation {
                    service: GROUP_SERVICE,
                    operation: mutation_id(MUTATION_TAG, &request.0),
                }
            }
        };
        self.admission
            .acquire(self.identity, access)
            .map_err(map_error)
    }

    fn settle(
        &mut self,
        permit: Self::Permit,
        settlement: groups::admission::Settlement,
    ) -> Result<(), groups::Error> {
        let settlement = match settlement {
            groups::admission::Settlement::NotDispatched => runtime::Settlement::Rejected,
            groups::admission::Settlement::Completed => runtime::Settlement::Committed,
            groups::admission::Settlement::Rejected => runtime::Settlement::Rejected,
            groups::admission::Settlement::Retained => runtime::Settlement::RecoveryRetained,
        };
        self.admission.settle(permit, settlement).map_err(map_error)
    }

    fn acquire_carrier(
        &mut self,
        effect: groups::admission::CarrierEffectId,
    ) -> Result<(), groups::Error> {
        if self.pending.is_some() {
            return Err(groups::Error::Busy);
        }
        let network = self.network.ok_or(groups::Error::Unavailable)?;
        if network.service() != GROUP_SERVICE
            || reference(network.admission().identity) != self.identity
        {
            return Err(groups::Error::Configuration);
        }
        let permit = self
            .admission
            .acquire_network(network, carrier_operation(effect))
            .map_err(map_error)?;
        // Nothing fallible runs between admission and ownership. Group dispatch
        // starts only after this returns.
        *self.pending = Some(PendingCarrier {
            effect,
            permit: Some(permit),
        });
        Ok(())
    }
}

pub(super) struct RecoveryGate<'a> {
    pub identity: core::IdentityReference,
    pub admission: &'a mut dyn owned::RecoveryAdmission,
    pub pending: &'a mut Option<PendingCarrier>,
}

impl groups::admission::CarrierRecovery for Gate<'_> {
    fn validate_carrier(
        &mut self,
        effect: groups::admission::CarrierEffectId,
    ) -> Result<(), groups::Error> {
        RecoveryGate {
            identity: self.identity,
            admission: self.admission,
            pending: self.pending,
        }
        .validate_carrier(effect)
    }

    fn settle_carrier(
        &mut self,
        effect: groups::admission::CarrierEffectId,
        settlement: groups::admission::Settlement,
    ) -> Result<(), groups::Error> {
        RecoveryGate {
            identity: self.identity,
            admission: self.admission,
            pending: self.pending,
        }
        .settle_carrier(effect, settlement)
    }
}

impl groups::admission::CarrierRecovery for RecoveryGate<'_> {
    fn validate_carrier(
        &mut self,
        effect: groups::admission::CarrierEffectId,
    ) -> Result<(), groups::Error> {
        let pending = self.pending.as_ref().ok_or(groups::Error::Configuration)?;
        if pending.effect != effect {
            return Err(groups::Error::Configuration);
        }
        self.admission
            .validate_existing(
                self.identity,
                GROUP_SERVICE,
                carrier_operation(effect),
                pending
                    .permit
                    .as_ref()
                    .ok_or(groups::Error::Configuration)?,
            )
            .map_err(map_error)
    }

    fn settle_carrier(
        &mut self,
        effect: groups::admission::CarrierEffectId,
        settlement: groups::admission::Settlement,
    ) -> Result<(), groups::Error> {
        let settlement = match settlement {
            groups::admission::Settlement::Completed => runtime::Settlement::Committed,
            groups::admission::Settlement::NotDispatched
            | groups::admission::Settlement::Rejected => runtime::Settlement::Rejected,
            // A carrier effect has no retained client row to take it over.
            groups::admission::Settlement::Retained => return Err(groups::Error::Configuration),
        };
        self.validate_carrier(effect)?;
        let pending = self.pending.as_mut().ok_or(groups::Error::Configuration)?;
        self.admission
            .settle_existing(&mut pending.permit, settlement)
            .map_err(map_error)?;
        *self.pending = None;
        Ok(())
    }
}

/// Busy and capacity refusals can clear on their own, so the group service
/// retries them. Every other refusal means the identity cannot do this work now.
pub(super) fn map_error(error: owned::AdmissionError) -> groups::Error {
    match error {
        owned::AdmissionError::Authority(core::Fault::Busy)
        | owned::AdmissionError::Runtime(runtime::Fault::CapacityExceeded) => groups::Error::Busy,
        owned::AdmissionError::Authority(_)
        | owned::AdmissionError::Runtime(_)
        | owned::AdmissionError::Store(_) => groups::Error::Unavailable,
    }
}
