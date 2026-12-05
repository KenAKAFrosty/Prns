//! The identity client used by Rust callers and the generated bindings.
//!
//! A request is queued on the owner when its future is first polled. After
//! that, dropping the future only drops the reply: the owner still runs the
//! request and keeps its effects.
use super::model::{Command, IdentityRecord, OperationRecord, PreparedTransition, Snapshot};
use crate::creation::{CreateOutcome, CreateRequestId, CreateRequestScope};
use prns_identities_core::{
    ApiError, CommandDigest, IdentityReference, Metadata, MetadataGuard, OperationState,
    OperationToken, ServiceId, SubmissionFailure, TransitionTarget,
};
use std::sync::Arc;
use tokio::sync::oneshot;

type Sender<T> = oneshot::Sender<Result<T, ApiError>>;

/// An identity request on its way to the owner's queue. Code that carries it
/// cannot read or change the request or forge its reply.
pub struct IdentityJob {
    pub(crate) message: Message,
}
pub(crate) enum Message {
    List(Sender<Vec<IdentityRecord>>),
    Operations(Sender<Vec<OperationRecord>>),
    FindReserved(Command, CommandDigest, Sender<Option<OperationToken>>),
    CancelReserved(OperationToken, Sender<()>),
    Prune(u64, Sender<()>),
    Scope(Sender<CreateRequestScope>),
    Create(
        CreateRequestId,
        CreateKey,
        Metadata,
        Vec<ServiceId>,
        Sender<CreateOutcome>,
    ),
    Abandon(CreateRequestId, Sender<CreateOutcome>),
    Retire(Vec<CreateRequestId>, Sender<CreateRequestScope>),
    Snapshot(IdentityReference, Sender<Snapshot>),
    #[cfg(feature = "contact-card")]
    ContactCard(
        IdentityReference,
        crate::contact_card::ServiceNameHash,
        String,
        Sender<Vec<u8>>,
    ),
    Prepare(
        IdentityReference,
        TransitionTarget,
        Sender<PreparedTransition>,
    ),
    Reserve(PreparedTransition, CommandDigest, Sender<OperationToken>),
    Begin(
        IdentityReference,
        OperationToken,
        PreparedTransition,
        Sender<OperationState>,
    ),
    Stop(
        IdentityReference,
        PreparedTransition,
        CommandDigest,
        Sender<OperationToken>,
    ),
    Operation(OperationToken, Command, Sender<OperationState>),
    Recover(IdentityReference, Sender<()>),
    Metadata(
        IdentityReference,
        MetadataGuard,
        Metadata,
        Sender<MetadataGuard>,
    ),
}
impl IdentityJob {
    pub(crate) fn identity_reference(&self) -> Option<IdentityReference> {
        let prepared = |value: &PreparedTransition| IdentityReference {
            id: value.identity.id,
            public_hash: value.identity.public_hash,
        };
        match &self.message {
            Message::Snapshot(reference, _)
            | Message::Prepare(reference, ..)
            | Message::Begin(reference, ..)
            | Message::Stop(reference, ..)
            | Message::Recover(reference, _)
            | Message::Metadata(reference, ..) => Some(*reference),
            #[cfg(feature = "contact-card")]
            Message::ContactCard(reference, ..) => Some(*reference),
            Message::Reserve(value, ..) => Some(prepared(value)),
            Message::FindReserved(Command::Transition(value), ..)
            | Message::Operation(_, Command::Transition(value), _) => Some(prepared(value)),
            Message::List(_)
            | Message::Operations(_)
            | Message::FindReserved(Command::Create(_), ..)
            | Message::Operation(_, Command::Create(_), _)
            | Message::CancelReserved(..)
            | Message::Prune(..)
            | Message::Scope(_)
            | Message::Create(..)
            | Message::Abandon(..)
            | Message::Retire(..) => None,
        }
    }
    pub(crate) fn uses_control_lane(&self) -> bool {
        let stopping = |target| {
            matches!(
                target,
                TransitionTarget::Pause
                    | TransitionTarget::Retire
                    | TransitionTarget::RemoveService(_)
            )
        };
        match &self.message {
            Message::Prepare(_, target, _) => stopping(*target),
            Message::Stop(..) => true,
            Message::Reserve(prepared, ..) | Message::Begin(_, _, prepared, _) => {
                stopping(prepared.target)
            }
            Message::List(_)
            | Message::Operations(_)
            | Message::FindReserved(..)
            | Message::CancelReserved(..)
            | Message::Prune(..)
            | Message::Scope(_)
            | Message::Create(..)
            | Message::Abandon(..)
            | Message::Retire(..)
            | Message::Snapshot(..)
            | Message::Operation(..)
            | Message::Recover(..)
            | Message::Metadata(..) => false,
            #[cfg(feature = "contact-card")]
            Message::ContactCard(..) => false,
        }
    }
}

/// Puts identity requests on an owner's queue. An error means the request was
/// not queued. Once a request is queued, the owner runs it even if the client
/// and the reply future are dropped.
pub trait SubmitIdentityJob: Send + Sync {
    fn submit(&self, job: IdentityJob) -> Result<(), SubmissionFailure>;
}

/// An existing private key to import. Foreign code can pass it along but
/// cannot read its bytes or build one. A key taken from a key owner's lease
/// keeps that lease until the import has finished.
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Object))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityImportKey"))]
pub struct ImportKey {
    secret: crate::IdentitySecretKey,
    _source: Option<crate::keys::KeyOwnerLease>,
}
impl From<crate::IdentitySecretKey> for ImportKey {
    fn from(secret: crate::IdentitySecretKey) -> Self {
        Self {
            secret,
            _source: None,
        }
    }
}
impl ImportKey {
    /// The key held by a key owner's lease. Not exported to foreign code.
    pub fn from_lease(lease: crate::keys::KeyOwnerLease) -> Self {
        let secret = crate::IdentitySecretKey::new(*lease.material().as_bytes());
        Self {
            secret,
            _source: Some(lease),
        }
    }
    pub(crate) fn secret(&self) -> &crate::IdentitySecretKey {
        &self.secret
    }
}

/// The private key of a new identity.
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityCreateKey"))]
pub enum CreateKey {
    /// Draw a new key from the operating system's random source.
    Generate,
    /// Store a copy of an existing key.
    Import { key: Arc<ImportKey> },
}
impl CreateKey {
    pub(crate) fn new_key(&self) -> crate::NewKey<'_> {
        match self {
            Self::Generate => crate::NewKey::Generate,
            Self::Import { key } => crate::NewKey::Import(key.secret()),
        }
    }
}

/// Sends catalog requests to one owner.
#[derive(Clone)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Object))]
pub struct IdentityCatalogClient {
    submit: Arc<dyn SubmitIdentityJob>,
    operation_capacity: usize,
    service_capacity: usize,
}
impl IdentityCatalogClient {
    /// A client that submits through `submit`. The capacities must be the
    /// owner's `OPERATIONS` and `SERVICES`; the client rejects larger requests
    /// before queueing them.
    pub fn new(
        submit: Arc<dyn SubmitIdentityJob>,
        operation_capacity: usize,
        service_capacity: usize,
    ) -> Self {
        Self {
            submit,
            operation_capacity,
            service_capacity,
        }
    }
    async fn request<T>(&self, build: impl FnOnce(Sender<T>) -> Message) -> Result<T, ApiError> {
        let (sender, receiver) = oneshot::channel();
        self.submit.submit(IdentityJob {
            message: build(sender),
        })?;
        receiver.await.map_err(|_| ApiError::WorkerStopped)?
    }
    fn services(&self, count: usize) -> Result<(), ApiError> {
        if count > self.service_capacity {
            Err(SubmissionFailure::Bounds.into())
        } else {
            Ok(())
        }
    }
    fn command(&self, command: &Command) -> Result<(), ApiError> {
        self.services(match command {
            Command::Create(value) => value.services.len(),
            Command::Transition(value) => value.review.entries.len(),
        })
    }
}
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
impl IdentityCatalogClient {
    pub async fn identities(&self) -> Result<Vec<IdentityRecord>, ApiError> {
        self.request(Message::List).await
    }
    pub async fn operations(&self) -> Result<Vec<OperationRecord>, ApiError> {
        self.request(Message::Operations).await
    }
    pub async fn find_reserved(
        &self,
        command: Command,
        digest: CommandDigest,
    ) -> Result<Option<OperationToken>, ApiError> {
        self.command(&command)?;
        self.request(|tx| Message::FindReserved(command, digest, tx))
            .await
    }
    pub async fn cancel_reserved(&self, token: OperationToken) -> Result<(), ApiError> {
        self.request(|tx| Message::CancelReserved(token, tx)).await
    }
    /// Forget completed operations up to `through_sequence`, after their
    /// results are saved. Fails while an operation in that range is
    /// unfinished or still holds a retired identity's key.
    pub async fn prune_completed(&self, through_sequence: u64) -> Result<(), ApiError> {
        self.request(|tx| Message::Prune(through_sequence, tx))
            .await
    }
    pub async fn creation_scope(&self) -> Result<CreateRequestScope, ApiError> {
        self.request(Message::Scope).await
    }
    /// Create an identity, or return the outcome of the creation already
    /// recorded under `id`. Save `id` and the arguments before calling, and
    /// retry with the same values after an uncertain result; a new `id` is a
    /// new identity. Retrying an import needs the same key again.
    pub async fn create_or_recover(
        &self,
        id: CreateRequestId,
        key: CreateKey,
        metadata: Metadata,
        services: Vec<ServiceId>,
    ) -> Result<CreateOutcome, ApiError> {
        self.services(services.len())?;
        self.request(|tx| Message::Create(id, key, metadata, services, tx))
            .await
    }
    /// Give up a creation that is waiting for its key, such as an import
    /// whose staged key file was torn. Calling again returns the same
    /// outcome.
    pub async fn abandon_creation(&self, id: CreateRequestId) -> Result<CreateOutcome, ApiError> {
        self.request(|tx| Message::Abandon(id, tx)).await
    }
    pub async fn retire_creations(
        &self,
        confirmed: Vec<CreateRequestId>,
    ) -> Result<CreateRequestScope, ApiError> {
        if confirmed.len() > self.operation_capacity {
            return Err(SubmissionFailure::Bounds.into());
        }
        self.request(|tx| Message::Retire(confirmed, tx)).await
    }
    /// Record a transition without starting it. Save the token and
    /// `prepared` before calling `begin`. If this reply is lost, find the
    /// token again with `find_reserved`.
    pub async fn reserve(
        &self,
        prepared: PreparedTransition,
        digest: CommandDigest,
    ) -> Result<OperationToken, ApiError> {
        self.services(prepared.review.entries.len())?;
        self.request(|tx| Message::Reserve(prepared, digest, tx))
            .await
    }
    pub async fn operation(
        &self,
        token: OperationToken,
        command: Command,
    ) -> Result<OperationState, ApiError> {
        self.command(&command)?;
        self.request(|tx| Message::Operation(token, command, tx))
            .await
    }
    /// A client for one identity. It does not check that the identity
    /// exists; each request does.
    pub fn identity(&self, reference: IdentityReference) -> Result<IdentityClient, ApiError> {
        Ok(IdentityClient {
            client: self.clone(),
            reference,
        })
    }
}

/// Sends requests about one identity to its owner.
#[derive(Clone)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Object))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityClient"))]
pub struct IdentityClient {
    client: IdentityCatalogClient,
    reference: IdentityReference,
}
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
impl IdentityClient {
    pub fn reference(&self) -> IdentityReference {
        self.reference
    }
    pub async fn snapshot(&self) -> Result<Snapshot, ApiError> {
        self.client
            .request(|tx| Message::Snapshot(self.reference, tx))
            .await
    }
    pub async fn prepare(&self, target: TransitionTarget) -> Result<PreparedTransition, ApiError> {
        self.client
            .request(|tx| Message::Prepare(self.reference, target, tx))
            .await
    }
    pub async fn begin(
        &self,
        token: OperationToken,
        prepared: PreparedTransition,
    ) -> Result<OperationState, ApiError> {
        self.client.services(prepared.review.entries.len())?;
        self.client
            .request(|tx| Message::Begin(self.reference, token, prepared, tx))
            .await
    }
    /// Reserve and begin a stopping transition (pause, retire or remove a
    /// service) in one request. Stopping requests use the owner's control
    /// queue and journal space kept for them, so they succeed when ordinary
    /// requests are full. Repeating the same arguments returns the same token.
    pub async fn apply_stop(
        &self,
        prepared: PreparedTransition,
        digest: CommandDigest,
    ) -> Result<OperationToken, ApiError> {
        self.client.services(prepared.review.entries.len())?;
        self.client
            .request(|tx| Message::Stop(self.reference, prepared, digest, tx))
            .await
    }
    pub async fn recover(&self) -> Result<(), ApiError> {
        self.client
            .request(|tx| Message::Recover(self.reference, tx))
            .await
    }
    pub async fn update_metadata(
        &self,
        expected: MetadataGuard,
        metadata: Metadata,
    ) -> Result<MetadataGuard, ApiError> {
        self.client
            .request(|tx| Message::Metadata(self.reference, expected, metadata, tx))
            .await
    }
}

#[cfg(feature = "contact-card")]
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
impl IdentityClient {
    /// Sign a contact card for this identity without activating it or any
    /// service. Paused identities can sign; retired identities and identities
    /// still being created cannot. Returns the card's bytes.
    pub async fn contact_card(
        &self,
        service_name_hash: crate::contact_card::ServiceNameHash,
        display_name: String,
    ) -> Result<Vec<u8>, ApiError> {
        crate::contact_card::validate_name(&display_name).map_err(ApiError::from)?;
        self.client
            .request(|tx| Message::ContactCard(self.reference, service_name_hash, display_name, tx))
            .await
    }
}
