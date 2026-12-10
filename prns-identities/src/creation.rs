//! Creating identities with caller-chosen request IDs.
//!
//! A caller asks [`IdentityStore::creation_scope`] for the current scope,
//! picks a random nonce, and saves the resulting [`CreateRequestId`] before
//! calling [`IdentityStore::create_or_recover`]. Calling again with the same ID
//! returns the same outcome, even after a crash; a new ID is a new identity.
//! The store keeps one record per request ID in the catalog file until the
//! caller confirms the outcome with [`IdentityStore::retire_creations`].

use crate::files::CatalogChange;
use crate::{Error, IdentityStore, NewKey, Result};
use prns_core::crypto::sha256;
use prns_identities_core::{
    validate_create_request, Action, Catalog, Command, CommandDigest, Coordinator, CreateRequest,
    Fault, KeySource, Metadata, OperationResult, OperationState, OperationToken, ServiceSet,
    Storage,
};

/// The catalog and retirement epoch a request ID belongs to. Retiring
/// requests moves the catalog to a new epoch; IDs from older epochs that were
/// never used are then rejected as expired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(
    feature = "uniffi-bindings",
    uniffi(name = "IdentityCreateRequestScope")
)]
pub struct CreateRequestScope {
    pub incarnation: [u8; 16],
    pub epoch: u64,
}

/// A caller-chosen name for one creation. Save it before submitting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityCreateRequestId"))]
pub struct CreateRequestId {
    pub scope: CreateRequestScope,
    pub nonce: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityCreateOutcome"))]
pub struct CreateOutcome {
    pub operation: OperationToken,
    pub result: OperationResult,
}

/// A new identity: where its key comes from, its metadata and the services it
/// starts with.
#[derive(Clone, Copy)]
pub struct NewIdentity<'a, const SERVICES: usize> {
    pub key: NewKey<'a>,
    pub metadata: Metadata,
    pub services: ServiceSet<SERVICES>,
}

impl<const SERVICES: usize> NewIdentity<'_, SERVICES> {
    /// The request the catalog records. It names an imported key by its
    /// identity hash only.
    pub fn intent(&self) -> CreateRequest<SERVICES> {
        CreateRequest {
            source: self.key.source(),
            metadata: self.metadata,
            services: self.services,
        }
    }
}

#[derive(Debug)]
pub enum CreateError {
    Storage(Error),
    Authority(Fault),
    /// The request ID was already used for a different identity.
    Conflict,
    /// The request ID belongs to an earlier epoch and was never used.
    Expired,
    /// The request ID names an epoch this catalog has not reached.
    FutureScope,
    ForeignCatalog,
    /// Every creation record is in use; retire some first.
    Capacity,
    UnknownRequest,
    /// The creation has not finished; call again with the same request ID.
    Pending,
    /// Another caller's unretired creation holds back pruning; retry after it
    /// retires its requests.
    PruningBlocked,
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(error) => write!(f, "identity creation storage failed: {error}"),
            Self::Authority(fault) => write!(f, "identity creation was refused: {fault}"),
            Self::Conflict => f.write_str("the creation request ID was used for another identity"),
            Self::Expired => f.write_str("the creation request ID has expired"),
            Self::FutureScope => {
                f.write_str("the creation request ID names an epoch the catalog has not reached")
            }
            Self::ForeignCatalog => {
                f.write_str("the creation request ID belongs to another catalog")
            }
            Self::Capacity => f.write_str("every creation record is in use"),
            Self::UnknownRequest => f.write_str("the creation request ID is not known"),
            Self::Pending => f.write_str("the creation has not finished"),
            Self::PruningBlocked => {
                f.write_str("another unretired creation holds back pruning of this one")
            }
        }
    }
}
impl std::error::Error for CreateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Authority(fault) => Some(fault),
            Self::Conflict
            | Self::Expired
            | Self::FutureScope
            | Self::ForeignCatalog
            | Self::Capacity
            | Self::UnknownRequest
            | Self::Pending
            | Self::PruningBlocked => None,
        }
    }
}
impl From<Error> for CreateError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}
impl From<Fault> for CreateError {
    fn from(error: Fault) -> Self {
        Self::Authority(error)
    }
}
impl From<prns_identities_core::Error<Error>> for CreateError {
    fn from(error: prns_identities_core::Error<Error>) -> Self {
        match error {
            prns_identities_core::Error::Fault(error) => Self::Authority(error),
            prns_identities_core::Error::Storage(error) => Self::Storage(error),
        }
    }
}
pub type CreateResult<T> = std::result::Result<T, CreateError>;

#[derive(Clone, Copy)]
pub(crate) struct Record<const SERVICES: usize> {
    request: CreateRequestId,
    intent: CreateRequest<SERVICES>,
    token: OperationToken,
    result: Option<OperationResult>,
}

/// Creation records that do not agree with the catalog they are stored with.
struct Inconsistent;

pub(crate) struct Evidence<const SERVICES: usize> {
    epoch: u64,
    records: Vec<Record<SERVICES>>,
}
impl<const SERVICES: usize> Evidence<SERVICES> {
    pub(crate) fn new() -> Self {
        Self {
            epoch: 1,
            records: Vec::new(),
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    fn scope(&self, incarnation: [u8; 16]) -> CreateRequestScope {
        CreateRequestScope {
            incarnation,
            epoch: self.epoch,
        }
    }

    fn check_scope(&self, scope: CreateRequestScope, incarnation: [u8; 16]) -> CreateResult<()> {
        if scope.incarnation != incarnation {
            return Err(CreateError::ForeignCatalog);
        }
        if scope.epoch > self.epoch {
            return Err(CreateError::FutureScope);
        }
        if scope.epoch == 0 {
            return Err(CreateError::Expired);
        }
        Ok(())
    }

    fn validate<const IDENTITIES: usize, const OPERATIONS: usize>(
        &self,
        catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> std::result::Result<(), Inconsistent> {
        if self.epoch == 0 || self.records.len() > OPERATIONS {
            return Err(Inconsistent);
        }
        for (index, record) in self.records.iter().enumerate() {
            if record.request.scope.incarnation != catalog.incarnation()
                || record.request.scope.epoch == 0
                || record.request.scope.epoch > self.epoch
                || record.token.incarnation != catalog.incarnation()
                || record.token.sequence == 0
                || record.token.sequence > catalog.issued_sequence()
                || record.token.digest != request_digest(record.request)
                || validate_create_request(&record.intent).is_err()
                || self.records[..index].iter().any(|earlier| {
                    earlier.request == record.request
                        || earlier.token.sequence == record.token.sequence
                })
            {
                return Err(Inconsistent);
            }
            if let Some(operation) = catalog.operations().find(|op| op.token == record.token) {
                if operation.command != Command::Create(record.intent) {
                    return Err(Inconsistent);
                }
                let result = match operation.state {
                    OperationState::Completed(result) => Some(result),
                    OperationState::Reserved
                    | OperationState::AwaitingKey
                    | OperationState::Transitioning => None,
                };
                if record.result != result {
                    return Err(Inconsistent);
                }
            } else if record.token.sequence > catalog.completed_floor() || record.result.is_none() {
                return Err(Inconsistent);
            }
            match record.result {
                Some(
                    OperationResult::Created { identity } | OperationResult::Existing { identity },
                ) => {
                    let identity_record = catalog
                        .identities()
                        .find(|entry| entry.id == identity)
                        .ok_or(Inconsistent)?;
                    if matches!(record.result, Some(OperationResult::Created { .. }))
                        && (identity.sequence != record.token.sequence
                            || record.intent.services != identity_record.initial_services)
                    {
                        return Err(Inconsistent);
                    }
                    let source_matches = match record.intent.source {
                        KeySource::Generate => {
                            !matches!(record.result, Some(OperationResult::Existing { .. }))
                        }
                        KeySource::Import { expected_hash } => {
                            identity_record.public_hash == expected_hash
                        }
                    };
                    if !source_matches {
                        return Err(Inconsistent);
                    }
                }
                Some(OperationResult::Cancelled | OperationResult::Abandoned) | None => {}
                Some(
                    OperationResult::Enabled { .. }
                    | OperationResult::Paused { .. }
                    | OperationResult::Retired { .. }
                    | OperationResult::RetirementBlocked { .. }
                    | OperationResult::ActivationFailed { .. }
                    | OperationResult::ServiceAdded { .. }
                    | OperationResult::ServiceRemoved { .. }
                    | OperationResult::ServiceRemovalBlocked { .. },
                ) => return Err(Inconsistent),
            }
        }
        Ok(())
    }

    fn capture<const IDENTITIES: usize, const OPERATIONS: usize>(
        &mut self,
        current: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
        next: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<bool> {
        let mut completed = false;
        for record in &mut self.records {
            let operation = next
                .operations()
                .find(|op| op.token == record.token)
                .or_else(|| current.operations().find(|op| op.token == record.token));
            if let Some(operation) = operation {
                if operation.command != Command::Create(record.intent) {
                    return Err(Error::Invariant);
                }
                if let OperationState::Completed(result) = operation.state {
                    if record.result.is_some_and(|old| old != result) {
                        return Err(Error::Invariant);
                    }
                    completed |= record.result.is_none();
                    record.result = Some(result);
                }
            }
        }
        Ok(completed)
    }
}

pub(crate) enum Change {
    Reserve { request: CreateRequestId },
    Retire(Vec<CreateRequestId>),
}

struct Update<'a, const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize> {
    store: &'a mut IdentityStore<IDENTITIES, OPERATIONS, SERVICES>,
    change: Option<Change>,
}
impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    Storage<IDENTITIES, OPERATIONS, SERVICES> for Update<'_, IDENTITIES, OPERATIONS, SERVICES>
{
    type Error = Error;
    fn load(&mut self, into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>) -> Result<()> {
        self.store.load(into)
    }
    fn compare_and_store(
        &mut self,
        revision: u64,
        next: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<()> {
        self.store
            .compare_and_store_creation(revision, next, self.change.take())
    }
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    IdentityStore<IDENTITIES, OPERATIONS, SERVICES>
{
    /// The scope for new request IDs. Reading it changes nothing.
    pub fn creation_scope(&self) -> CreateRequestScope {
        CreateRequestScope {
            incarnation: self.head.incarnation,
            epoch: self.head.creation_epoch,
        }
    }

    /// Create the identity, or return the outcome of an earlier call with the
    /// same `request`. This only creates the identity; it does not enable it.
    ///
    /// After a storage error, reload the coordinator and call again with the
    /// same `request`. Pass the same imported key again when retrying an
    /// import.
    pub fn create_or_recover(
        &mut self,
        coordinator: &mut Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        request: CreateRequestId,
        identity: NewIdentity<'_, SERVICES>,
    ) -> CreateResult<CreateOutcome> {
        self.create_or_recover_validated(coordinator, request, identity, |_| Ok(()))
    }

    /// As `create_or_recover`, with `validate` checking the metadata of a new
    /// request. A retried request is not checked again, so a changed policy
    /// cannot strand a creation that is already under way.
    pub(crate) fn create_or_recover_validated(
        &mut self,
        coordinator: &mut Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        request: CreateRequestId,
        identity: NewIdentity<'_, SERVICES>,
        validate: impl FnOnce(Metadata) -> std::result::Result<(), Fault>,
    ) -> CreateResult<CreateOutcome> {
        self.validate_owner(coordinator)?;
        let intent = identity.intent();
        let mut catalog = Box::new(Catalog::unloaded());
        let evidence = self.read_envelope(&mut catalog)?;
        evidence.check_scope(request.scope, catalog.incarnation())?;
        let existing = evidence
            .records
            .iter()
            .find(|record| record.request == request)
            .copied();
        if existing.is_some_and(|record| record.intent != intent) {
            return Err(CreateError::Conflict);
        }
        validate_create_request(&intent)?;
        let token = if let Some(record) = existing {
            if let Some(result) = record.result {
                self.settle_retained_key(coordinator, record.token)?;
                self.prune_creation_operations(coordinator)?;
                return Ok(CreateOutcome {
                    operation: record.token,
                    result,
                });
            }
            record.token
        } else {
            if request.scope.epoch != evidence.epoch {
                return Err(CreateError::Expired);
            }
            if evidence.records.len() == OPERATIONS {
                return Err(CreateError::Capacity);
            }
            validate(intent.metadata)?;
            let mut update = Update {
                store: self,
                change: Some(Change::Reserve { request }),
            };
            coordinator.reserve(
                &mut update,
                Command::Create(intent),
                request_digest(request),
            )?
        };
        coordinator.begin(self, token, &Command::Create(intent))?;
        if let Some(Action::PublishKey { ticket, .. }) = coordinator.action(token)? {
            let key = self.publish_key(coordinator, ticket, identity.key)?;
            coordinator.ack_key(self, ticket, key)?;
        }
        let operation = *coordinator.operation(token)?;
        self.settle_retained_key(coordinator, token)?;
        let OperationState::Completed(result) = operation.state else {
            return Err(CreateError::Pending);
        };
        self.prune_creation_operations(coordinator)?;
        Ok(CreateOutcome {
            operation: token,
            result,
        })
    }

    /// Give up a creation that is waiting for its key, for example after its
    /// imported key's stage file was torn. Deletes any key file the creation
    /// wrote, then records the creation as abandoned, which frees its slot.
    /// Calling again returns the same outcome. Retire the request afterwards as
    /// for any other outcome.
    pub fn abandon_creation(
        &mut self,
        coordinator: &mut Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        request: CreateRequestId,
    ) -> CreateResult<CreateOutcome> {
        self.validate_owner(coordinator)?;
        let mut catalog = Box::new(Catalog::unloaded());
        let evidence = self.read_envelope(&mut catalog)?;
        evidence.check_scope(request.scope, catalog.incarnation())?;
        let record = evidence
            .records
            .iter()
            .find(|record| record.request == request)
            .copied()
            .ok_or(CreateError::UnknownRequest)?;
        let abandoned = CreateOutcome {
            operation: record.token,
            result: OperationResult::Abandoned,
        };
        if let Some(result) = record.result {
            return if result == OperationResult::Abandoned {
                Ok(abandoned)
            } else {
                Err(Fault::NotAwaitingKey.into())
            };
        }
        let Some(Action::PublishKey { key_reference, .. }) = coordinator.action(record.token)?
        else {
            return Err(Fault::NotAwaitingKey.into());
        };
        self.discard_unrecorded_key(key_reference)?;
        coordinator.abandon_creation(self, record.token)?;
        self.prune_creation_operations(coordinator)?;
        Ok(abandoned)
    }

    /// Forget the records of finished creations once their outcomes are saved,
    /// and move to a new scope epoch in the same write. Unfinished creations
    /// cannot be retired. IDs already retired in an earlier epoch are ignored,
    /// so the call can be repeated after a lost reply.
    pub fn retire_creations(
        &mut self,
        coordinator: &mut Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        confirmed: &[CreateRequestId],
    ) -> CreateResult<CreateRequestScope> {
        self.validate_owner(coordinator)?;
        if confirmed.len() > OPERATIONS {
            return Err(CreateError::Capacity);
        }
        let mut catalog = Box::new(Catalog::unloaded());
        let evidence = self.read_envelope(&mut catalog)?;
        let mut remove = Vec::new();
        remove
            .try_reserve_exact(confirmed.len())
            .map_err(|_| Error::Bounds)?;
        for request in confirmed {
            evidence.check_scope(request.scope, catalog.incarnation())?;
            match evidence
                .records
                .iter()
                .find(|record| record.request == *request)
            {
                Some(record) => {
                    if record.result.is_none()
                        || catalog.operations().any(|operation| {
                            operation.token == record.token && operation.unpublished_key.is_some()
                        })
                    {
                        return Err(CreateError::Pending);
                    }
                    if !remove.contains(request) {
                        remove.push(*request);
                    }
                }
                None if request.scope.epoch < evidence.epoch => {}
                None => return Err(CreateError::UnknownRequest),
            }
        }
        if remove.is_empty() {
            return Ok(evidence.scope(catalog.incarnation()));
        }
        self.prune_creation_operations(coordinator)?;
        if evidence.records.iter().any(|record| {
            remove.contains(&record.request)
                && record.token.sequence > coordinator.snapshot().completed_floor()
        }) {
            return Err(CreateError::PruningBlocked);
        }
        let epoch = evidence.epoch.checked_add(1).ok_or(Fault::Exhausted)?;
        let mut update = Update {
            store: self,
            change: Some(Change::Retire(remove)),
        };
        coordinator.checkpoint(&mut update)?;
        Ok(CreateRequestScope {
            incarnation: catalog.incarnation(),
            epoch,
        })
    }

    fn settle_retained_key(
        &mut self,
        coordinator: &mut Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        token: OperationToken,
    ) -> CreateResult<()> {
        let reference = coordinator
            .snapshot()
            .operations()
            .find(|operation| operation.token == token)
            .and_then(|operation| operation.unpublished_key);
        if let Some(reference) = reference {
            self.account_retained_key(coordinator, token, reference)?;
            coordinator.acknowledge_retained_key(self, token, reference)?;
        }
        Ok(())
    }

    fn prune_creation_operations(
        &mut self,
        coordinator: &mut Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
    ) -> CreateResult<()> {
        let mut catalog = Box::new(Catalog::unloaded());
        let evidence = self.read_envelope(&mut catalog)?;
        let through = coordinator
            .snapshot()
            .operations()
            .filter(|operation| {
                operation.unpublished_key.is_some()
                    || !evidence.records.iter().any(|record| {
                        record.token == operation.token
                            && record.result.is_some_and(|result| {
                                operation.state == OperationState::Completed(result)
                            })
                    })
            })
            .map(|operation| operation.token.sequence - 1)
            .min()
            .unwrap_or(coordinator.snapshot().issued_sequence());
        coordinator.prune_completed(self, through)?;
        Ok(())
    }

    pub(crate) fn compare_and_store_creation(
        &mut self,
        expected_revision: u64,
        next: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
        change: Option<Change>,
    ) -> Result<()> {
        let mut current = Box::new(Catalog::unloaded());
        let mut evidence = self.read_envelope(&mut current)?;
        if current.revision() != expected_revision {
            return Err(Error::RevisionMismatch {
                expected: expected_revision,
                found: current.revision(),
            });
        }
        if current.incarnation() != next.incarnation() {
            return Err(Error::ForeignCatalog);
        }
        if expected_revision.checked_add(1) != Some(next.revision()) {
            return Err(Error::Invariant);
        }
        let completed = evidence.capture(&current, next)?;
        let change = match change {
            Some(Change::Reserve { request }) => {
                if evidence.records.len() >= OPERATIONS
                    || request.scope != evidence.scope(next.incarnation())
                    || evidence
                        .records
                        .iter()
                        .any(|record| record.request == request)
                    || current.issued_sequence().checked_add(1) != Some(next.issued_sequence())
                {
                    return Err(Error::Invariant);
                }
                let operation = next
                    .operations()
                    .find(|op| op.token.sequence == next.issued_sequence())
                    .ok_or(Error::Invariant)?;
                let Command::Create(intent) = operation.command else {
                    return Err(Error::Invariant);
                };
                if operation.state != OperationState::Reserved
                    || operation.token.digest != request_digest(request)
                {
                    return Err(Error::Invariant);
                }
                evidence
                    .records
                    .try_reserve_exact(1)
                    .map_err(|_| Error::Bounds)?;
                evidence.records.push(Record {
                    request,
                    intent,
                    token: operation.token,
                    result: None,
                });
                CatalogChange::CreateRequest
            }
            Some(Change::Retire(requests)) => {
                for request in &requests {
                    let record = evidence
                        .records
                        .iter()
                        .find(|record| record.request == *request)
                        .ok_or(Error::Invariant)?;
                    if record.result.is_none()
                        || next
                            .operations()
                            .any(|op| op.token == record.token && op.unpublished_key.is_some())
                    {
                        return Err(Error::Invariant);
                    }
                }
                evidence
                    .records
                    .retain(|record| !requests.contains(&record.request));
                evidence.epoch = evidence.epoch.checked_add(1).ok_or(Error::Bounds)?;
                CatalogChange::CreateRetire
            }
            None if completed => CatalogChange::CreateResult,
            None if next.completed_floor() != current.completed_floor()
                && !evidence.records.is_empty() =>
            {
                CatalogChange::CreatePrune
            }
            None => CatalogChange::Update,
        };
        evidence
            .validate(next)
            .map_err(|Inconsistent| Error::Invariant)?;
        self.write_catalog(next, &evidence, change)
    }
}

fn request_digest(request: CreateRequestId) -> CommandDigest {
    let mut bytes = [0; 72];
    bytes[..16].copy_from_slice(b"PRNS-CREATE-ID01");
    bytes[16..32].copy_from_slice(&request.scope.incarnation);
    bytes[32..40].copy_from_slice(&request.scope.epoch.to_be_bytes());
    bytes[40..].copy_from_slice(&request.nonce);
    CommandDigest(sha256(&bytes))
}

pub(crate) fn envelope_bound<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
>() -> Result<usize> {
    let catalog = prns_identities_codec::max_encoded_len::<IDENTITIES, OPERATIONS, SERVICES>()
        .ok_or(Error::Bounds)?;
    let record = prns_identities_codec::max_create_request_encoded_len::<SERVICES>()
        .and_then(|n| n.checked_add(120))
        .ok_or(Error::Bounds)?;
    OPERATIONS
        .checked_mul(record)
        .and_then(|n| n.checked_add(catalog))
        .and_then(|n| n.checked_add(16))
        .ok_or(Error::Bounds)
}

pub(crate) fn encode_envelope<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
>(
    catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    evidence: &Evidence<SERVICES>,
    maximum: usize,
) -> Result<Vec<u8>> {
    evidence
        .validate(catalog)
        .map_err(|Inconsistent| Error::Invariant)?;
    let catalog_bound =
        prns_identities_codec::max_encoded_len::<IDENTITIES, OPERATIONS, SERVICES>()
            .ok_or(Error::Bounds)?;
    let mut catalog_bytes = vec![0; catalog_bound];
    let catalog_length = prns_identities_codec::encode(catalog, &mut catalog_bytes)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(maximum)
        .map_err(|_| Error::Bounds)?;
    bytes.extend_from_slice(
        &u32::try_from(catalog_length)
            .map_err(|_| Error::Bounds)?
            .to_be_bytes(),
    );
    bytes.extend_from_slice(&catalog_bytes[..catalog_length]);
    bytes.extend_from_slice(&evidence.epoch.to_be_bytes());
    bytes.extend_from_slice(
        &u32::try_from(evidence.records.len())
            .map_err(|_| Error::Bounds)?
            .to_be_bytes(),
    );
    let mut intent = vec![
        0;
        prns_identities_codec::max_create_request_encoded_len::<SERVICES>()
            .ok_or(Error::Bounds)?
    ];
    for record in &evidence.records {
        bytes.extend_from_slice(&record.request.scope.epoch.to_be_bytes());
        bytes.extend_from_slice(&record.request.nonce);
        bytes.extend_from_slice(&record.token.sequence.to_be_bytes());
        let used = prns_identities_codec::encode_create_request(&record.intent, &mut intent)?;
        bytes.extend_from_slice(
            &u32::try_from(used)
                .map_err(|_| Error::Bounds)?
                .to_be_bytes(),
        );
        bytes.extend_from_slice(&intent[..used]);
        let mut result = [0; 64];
        let used = match record.result {
            Some(value) => prns_identities_codec::encode_operation_result(&value, &mut result)?,
            None => 0,
        };
        bytes.push(u8::try_from(used).map_err(|_| Error::Bounds)?);
        bytes.extend_from_slice(&result[..used]);
    }
    if bytes.len() > maximum {
        return Err(Error::Bounds);
    }
    Ok(bytes)
}

pub(crate) fn decode_envelope<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
>(
    bytes: &[u8],
    into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>,
) -> Result<Evidence<SERVICES>> {
    let mut reader = Reader(bytes);
    let catalog_length = usize::try_from(reader.u32()?).map_err(|_| Error::Bounds)?;
    prns_identities_codec::decode(reader.take(catalog_length)?, into)?;
    let epoch = reader.u64()?;
    let count = usize::try_from(reader.u32()?).map_err(|_| Error::Bounds)?;
    if count > OPERATIONS {
        return Err(Error::Bounds);
    }
    let mut records = Vec::new();
    records
        .try_reserve_exact(count)
        .map_err(|_| Error::Bounds)?;
    for _ in 0..count {
        let request = CreateRequestId {
            scope: CreateRequestScope {
                incarnation: into.incarnation(),
                epoch: reader.u64()?,
            },
            nonce: reader.take(32)?.try_into().map_err(|_| Error::Corrupt)?,
        };
        let token = OperationToken {
            incarnation: into.incarnation(),
            sequence: reader.u64()?,
            digest: request_digest(request),
        };
        let length = usize::try_from(reader.u32()?).map_err(|_| Error::Bounds)?;
        let intent = prns_identities_codec::decode_create_request(reader.take(length)?)?;
        let length = usize::from(reader.take(1)?[0]);
        let result = if length == 0 {
            None
        } else {
            Some(prns_identities_codec::decode_operation_result(
                reader.take(length)?,
            )?)
        };
        records.push(Record {
            request,
            intent,
            token,
            result,
        });
    }
    if !reader.0.is_empty() {
        return Err(Error::Corrupt);
    }
    let evidence = Evidence { epoch, records };
    evidence
        .validate(into)
        .map_err(|Inconsistent| Error::Corrupt)?;
    Ok(evidence)
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(Error::Corrupt);
        }
        let (value, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(value)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().map_err(|_| Error::Corrupt)?,
        ))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().map_err(|_| Error::Corrupt)?,
        ))
    }
}
