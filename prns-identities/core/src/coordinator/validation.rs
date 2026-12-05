//! Validation of commands, reports and whole catalogs.

use super::service_configuration;
use crate::model::{
    Catalog, Command, CreateRequest, DependencyReport, DesiredState, Fault, KeyReference,
    KeySource, LocalIdentityId, Metadata, OperationResult, OperationState, OperationToken,
    RetirementBlock, ServiceSet, TransitionPhase, TransitionTarget, CATALOG_FORMAT,
};

pub(super) fn validate_metadata(metadata: Metadata) -> Result<(), Fault> {
    if metadata.is_valid() {
        Ok(())
    } else {
        Err(Fault::InvalidMetadata)
    }
}

fn validate_services<const SERVICES: usize>(services: &ServiceSet<SERVICES>) -> Result<(), Fault> {
    let mut ended = false;
    for (index, entry) in services.entries.iter().enumerate() {
        match entry {
            None => ended = true,
            Some(service) => {
                if ended || services.entries[..index].contains(&Some(*service)) {
                    return Err(Fault::InvalidServices);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn validate_report<const SERVICES: usize>(
    report: &DependencyReport<SERVICES>,
    services: &ServiceSet<SERVICES>,
) -> Result<(), Fault> {
    if !report.complete {
        return Err(Fault::IncompleteReport);
    }
    if report.entries.iter().flatten().count() != services.iter().count() {
        return Err(Fault::InvalidReport);
    }
    for (index, entry) in report.entries.iter().enumerate() {
        if let Some(entry) = entry {
            if !services.iter().any(|service| service == entry.service)
                || report.entries[..index]
                    .iter()
                    .flatten()
                    .any(|earlier| earlier.service == entry.service)
            {
                return Err(Fault::InvalidReport);
            }
        }
    }
    Ok(())
}

pub(super) fn reports_equal<const SERVICES: usize>(
    left: &DependencyReport<SERVICES>,
    right: &DependencyReport<SERVICES>,
) -> bool {
    left.complete == right.complete
        && left.other_key_uses == right.other_key_uses
        && left.entries.iter().flatten().count() == right.entries.iter().flatten().count()
        && left
            .entries
            .iter()
            .flatten()
            .all(|entry| right.entries.iter().flatten().any(|other| other == entry))
}

pub(super) fn validate_service_target<const SERVICES: usize>(
    target: TransitionTarget,
    services: &ServiceSet<SERVICES>,
) -> Result<(), Fault> {
    match target {
        TransitionTarget::AddService(service) => {
            if services.iter().any(|id| id == service) {
                return Err(Fault::InvalidServices);
            }
            if services.iter().count() == SERVICES {
                return Err(Fault::CapacityExceeded);
            }
        }
        TransitionTarget::RemoveService(service) => {
            if !services.iter().any(|id| id == service) {
                return Err(Fault::InvalidServices);
            }
        }
        TransitionTarget::Enable | TransitionTarget::Pause | TransitionTarget::Retire => {}
    }
    Ok(())
}

pub(super) fn retirement_block<const SERVICES: usize>(
    report: &DependencyReport<SERVICES>,
) -> Option<RetirementBlock> {
    if !report.complete {
        return Some(RetirementBlock::IncompleteReport);
    }
    for entry in report.entries.iter().flatten() {
        if !entry.quiescence_supported {
            return Some(RetirementBlock::UnqualifiedService);
        }
        if entry.recovery_pending {
            return Some(RetirementBlock::RecoveryPending);
        }
        if entry.authority_count != 0 {
            return Some(RetirementBlock::AuthorityOwned);
        }
        if entry.unsettled_control != 0 {
            return Some(RetirementBlock::UnsettledControl);
        }
        if entry.pending_messages != 0 {
            return Some(RetirementBlock::PendingMessages);
        }
    }
    None
}

/// Validate the canonical creation intent independently of reserving an operation.
pub fn validate_create_request<const SERVICES: usize>(
    request: &CreateRequest<SERVICES>,
) -> Result<(), Fault> {
    validate_metadata(request.metadata)?;
    validate_services(&request.services)
}

pub(super) fn validate_command<const SERVICES: usize>(
    command: &Command<SERVICES>,
) -> Result<(), Fault> {
    match command {
        Command::Create(request) => validate_create_request(request),
        Command::Transition(prepared) => {
            if prepared.identity.id.sequence == 0 || prepared.identity.lifecycle_revision == 0 {
                return Err(Fault::UnknownIdentity);
            }
            if !prepared.review.complete {
                return Err(Fault::IncompleteReport);
            }
            let reviewed = |service| {
                prepared
                    .review
                    .entries
                    .iter()
                    .flatten()
                    .any(|entry| entry.service == service)
            };
            let target_matches_review = match prepared.target {
                TransitionTarget::AddService(service) => !reviewed(service),
                TransitionTarget::RemoveService(service) => reviewed(service),
                TransitionTarget::Enable | TransitionTarget::Pause | TransitionTarget::Retire => {
                    true
                }
            };
            if !target_matches_review {
                return Err(Fault::InvalidServices);
            }
            for (index, entry) in prepared.review.entries.iter().enumerate() {
                if entry.as_ref().is_some_and(|entry| {
                    prepared.review.entries[..index]
                        .iter()
                        .flatten()
                        .any(|prior| prior.service == entry.service)
                }) {
                    return Err(Fault::InvalidReport);
                }
            }
            Ok(())
        }
    }
}

/// Ordinary reservations never consume the last stop slot of a current or
/// prospectively enabled identity. The atomic stop path changes desired state
/// before consuming its own slot, and therefore cannot steal another's reserve.
pub(super) fn check_stop_capacity<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
>(
    catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
) -> Result<(), Fault> {
    let protected = catalog
        .identities()
        .filter(|identity| {
            identity.desired == DesiredState::Enabled
                || catalog.operations().any(|operation| {
                    operation.state == OperationState::Reserved
                        && matches!(operation.command,
                Command::Transition(prepared) if prepared.identity.id == identity.id
                    && prepared.target == TransitionTarget::Enable)
                })
        })
        .count();
    let free = catalog
        .operations
        .iter()
        .filter(|operation| operation.is_none())
        .count();
    if free < protected {
        Err(Fault::CapacityExceeded)
    } else {
        Ok(())
    }
}

/// Validate typed decoded storage before it can authorize effects. Callers may
/// also use this on a checkpoint before submitting it to their durable adapter.
pub fn validate_catalog<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
) -> Result<(), Fault> {
    if catalog.format != CATALOG_FORMAT
        || catalog.incarnation == [0; 16]
        || catalog.completed_floor > catalog.issued_sequence
        || catalog.session > catalog.revision
        || (catalog.revision != 0 && catalog.session == 0)
        || catalog.issued_sequence > catalog.revision
    {
        return Err(Fault::InvalidCatalog);
    }
    let retained = catalog.issued_sequence - catalog.completed_floor;
    if retained != catalog.operations().count() as u64 || retained > OPERATIONS as u64 {
        return Err(Fault::InvalidCatalog);
    }
    for (index, operation) in catalog.operations.iter().enumerate() {
        let Some(operation) = operation else {
            continue;
        };
        if operation.token.incarnation != catalog.incarnation
            || operation.token.sequence <= catalog.completed_floor
            || operation.token.sequence > catalog.issued_sequence
            || catalog.operations[..index]
                .iter()
                .flatten()
                .any(|earlier| earlier.token.sequence == operation.token.sequence)
            || validate_command(&operation.command).is_err()
        {
            return Err(Fault::InvalidCatalog);
        }
        match (operation.state, operation.command) {
            (OperationState::Reserved, Command::Create(_) | Command::Transition(_)) => {}
            (OperationState::AwaitingKey, Command::Create(_)) => {
                if catalog
                    .identities()
                    .any(|identity| identity.id.sequence == operation.token.sequence)
                {
                    return Err(Fault::InvalidCatalog);
                }
            }
            (OperationState::Transitioning, Command::Transition(prepared)) => {
                if !catalog.identities().any(|identity| {
                    identity.id == prepared.identity.id
                        && identity
                            .pending
                            .is_some_and(|pending| pending.operation == operation.token)
                }) {
                    return Err(Fault::InvalidCatalog);
                }
            }
            (OperationState::Completed(result), command) => {
                validate_result(catalog, operation.token, command, result)?;
            }
            (OperationState::AwaitingKey, Command::Transition(_))
            | (OperationState::Transitioning, Command::Create(_)) => {
                return Err(Fault::InvalidCatalog);
            }
        }
        if let Some(reference) = operation.unpublished_key {
            if reference
                != KeyReference::for_identity(LocalIdentityId {
                    incarnation: operation.token.incarnation,
                    sequence: operation.token.sequence,
                })
                || !matches!(
                    (operation.command, operation.state),
                    (
                        Command::Create(CreateRequest {
                            source: KeySource::Import { .. },
                            ..
                        }),
                        OperationState::Completed(OperationResult::Existing { .. })
                    )
                )
            {
                return Err(Fault::InvalidCatalog);
            }
        }
    }
    let creation_reservations = catalog
        .operations()
        .filter(|operation| operation.state == OperationState::AwaitingKey)
        .count();
    if catalog
        .identities()
        .count()
        .saturating_add(creation_reservations)
        > IDENTITIES
    {
        return Err(Fault::InvalidCatalog);
    }
    for (index, identity) in catalog.identities.iter().enumerate() {
        let Some(identity) = identity else {
            continue;
        };
        if identity.id.incarnation != catalog.incarnation
            || identity.id.sequence == 0
            || identity.id.sequence > catalog.issued_sequence
            || identity.key_reference != KeyReference::for_identity(identity.id)
            || identity.lifecycle_revision == 0
            || identity.metadata_revision == 0
            || identity.lifecycle_revision > catalog.revision
            || identity.metadata_revision > catalog.revision
            || validate_metadata(identity.metadata).is_err()
            || validate_services(&identity.services).is_err()
            || validate_services(&identity.initial_services).is_err()
            || (identity.lifecycle_revision == 1 && identity.services != identity.initial_services)
            || catalog.identities[..index].iter().flatten().any(|earlier| {
                earlier.id == identity.id
                    || earlier.public_hash == identity.public_hash
                    || earlier.key_reference == identity.key_reference
            })
        {
            return Err(Fault::InvalidCatalog);
        }
        if identity.id.sequence > catalog.completed_floor
            && !catalog.operations().any(|operation| {
                operation.token.sequence == identity.id.sequence
                    && operation.state
                        == OperationState::Completed(OperationResult::Created {
                            identity: identity.id,
                        })
            })
        {
            return Err(Fault::InvalidCatalog);
        }
        if identity.recovery_cleanup.is_some()
            && (identity.desired != DesiredState::Enabled || identity.pending.is_some())
        {
            return Err(Fault::InvalidCatalog);
        }
        if let Some(pending) = identity.pending {
            if identity.desired == DesiredState::Retired {
                return Err(Fault::InvalidCatalog);
            }
            let operation = catalog
                .operations()
                .find(|operation| operation.token == pending.operation)
                .ok_or(Fault::InvalidCatalog)?;
            let Command::Transition(prepared) = operation.command else {
                return Err(Fault::InvalidCatalog);
            };
            if operation.state != OperationState::Transitioning
                || prepared.identity.id != identity.id
                || prepared.identity.public_hash != identity.public_hash
                || pending.target != prepared.target
                || prepared.identity.lifecycle_revision.checked_add(1)
                    != Some(identity.lifecycle_revision)
                || validate_report(&prepared.review, &identity.services).is_err()
                || validate_service_target(prepared.target, &identity.services).is_err()
            {
                return Err(Fault::InvalidCatalog);
            }
            let phase_matches = match pending.target {
                TransitionTarget::Enable => matches!(
                    (pending.phase, identity.desired),
                    (TransitionPhase::Activating, DesiredState::Enabled)
                        | (TransitionPhase::ActivationCleanup(_), DesiredState::Paused)
                ),
                TransitionTarget::Pause
                | TransitionTarget::Retire
                | TransitionTarget::RemoveService(_) => {
                    pending.phase == TransitionPhase::Quiescing
                        && identity.desired == DesiredState::Paused
                }
                TransitionTarget::AddService(_) => {
                    matches!(
                        pending.phase,
                        TransitionPhase::Quiescing | TransitionPhase::InitializingService
                    ) && identity.desired == DesiredState::Paused
                }
            };
            if !phase_matches {
                return Err(Fault::InvalidCatalog);
            }
        }
    }
    if check_stop_capacity(catalog).is_err() {
        return Err(Fault::InvalidCatalog);
    }
    Ok(())
}

fn validate_result<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    token: OperationToken,
    command: Command<SERVICES>,
    result: OperationResult,
) -> Result<(), Fault> {
    let id = match result {
        OperationResult::Created { identity }
        | OperationResult::Existing { identity }
        | OperationResult::Enabled { identity }
        | OperationResult::Paused { identity }
        | OperationResult::Retired { identity }
        | OperationResult::RetirementBlocked { identity, .. }
        | OperationResult::ActivationFailed { identity, .. }
        | OperationResult::ServiceAdded { identity, .. }
        | OperationResult::ServiceRemoved { identity, .. }
        | OperationResult::ServiceRemovalBlocked { identity, .. } => identity,
        OperationResult::Cancelled => return Ok(()),
        OperationResult::Abandoned => {
            return match command {
                Command::Create(_) => Ok(()),
                Command::Transition(_) => Err(Fault::InvalidCatalog),
            };
        }
    };
    let identity = catalog
        .identities()
        .find(|identity| identity.id == id)
        .ok_or(Fault::InvalidCatalog)?;
    let valid = match command {
        Command::Create(request) => match result {
            OperationResult::Created { .. } => {
                id.sequence == token.sequence
                    && request.services == identity.initial_services
                    && match request.source {
                        KeySource::Generate => true,
                        KeySource::Import { expected_hash } => {
                            identity.public_hash == expected_hash
                        }
                    }
            }
            OperationResult::Existing { .. } => match request.source {
                KeySource::Generate => false,
                KeySource::Import { expected_hash } => identity.public_hash == expected_hash,
            },
            OperationResult::Enabled { .. }
            | OperationResult::Paused { .. }
            | OperationResult::Retired { .. }
            | OperationResult::RetirementBlocked { .. }
            | OperationResult::ActivationFailed { .. }
            | OperationResult::ServiceAdded { .. }
            | OperationResult::ServiceRemoved { .. }
            | OperationResult::ServiceRemovalBlocked { .. }
            | OperationResult::Cancelled
            | OperationResult::Abandoned => false,
        },
        Command::Transition(prepared) => {
            // A later lifecycle change supersedes this result, so the current
            // record can no longer be checked against it.
            let superseded = prepared.identity.lifecycle_revision.checked_add(1)
                != Some(identity.lifecycle_revision);
            let report_matches =
                || superseded || validate_report(&prepared.review, &identity.services).is_ok();
            let services_match = || {
                superseded
                    || (identity.desired == DesiredState::Paused
                        && identity.pending.is_none()
                        && service_configuration::result_matches_set(
                            &prepared,
                            result,
                            &identity.services,
                        ))
            };
            let result_matches = match prepared.target {
                TransitionTarget::Enable => {
                    matches!(
                        result,
                        OperationResult::Enabled { .. } | OperationResult::ActivationFailed { .. }
                    ) && report_matches()
                }
                TransitionTarget::Pause => {
                    matches!(result, OperationResult::Paused { .. }) && report_matches()
                }
                TransitionTarget::Retire => {
                    matches!(
                        result,
                        OperationResult::Retired { .. } | OperationResult::RetirementBlocked { .. }
                    ) && report_matches()
                }
                TransitionTarget::AddService(expected) => {
                    matches!(result, OperationResult::ServiceAdded { service, .. } if service == expected)
                        && services_match()
                }
                TransitionTarget::RemoveService(expected) => {
                    matches!(
                        result,
                        OperationResult::ServiceRemoved { service, .. }
                            | OperationResult::ServiceRemovalBlocked { service, .. }
                            if service == expected
                    ) && services_match()
                }
            };
            prepared.identity.id == id
                && prepared.identity.public_hash == identity.public_hash
                && prepared
                    .identity
                    .lifecycle_revision
                    .checked_add(1)
                    .is_some_and(|revision| revision <= identity.lifecycle_revision)
                && (!matches!(result, OperationResult::Retired { .. })
                    || (identity.desired == DesiredState::Retired
                        && identity.pending.is_none()
                        && identity.recovery_cleanup.is_none()
                        && validate_report(&prepared.review, &identity.services).is_ok()))
                && result_matches
        }
    };
    if valid {
        Ok(())
    } else {
        Err(Fault::InvalidCatalog)
    }
}
