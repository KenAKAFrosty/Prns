//! The bounded values of an identity catalog. A [`Catalog`] can only be built
//! empty, copied from another catalog, or overwritten through
//! [`Catalog::overwrite`], which validates the result.

use core::fmt;
use prns_core::identity::IdentityHash;

pub const CATALOG_FORMAT: u16 = 1;
pub const LOCAL_LABEL_BYTES: usize = 64;
pub const PUBLISHED_NAME_BYTES: usize = 128;
const KEY_REFERENCE_TAG: &[u8; 8] = b"IDENTITY";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityLocalId"))]
pub struct LocalIdentityId {
    pub incarnation: [u8; 16],
    pub sequence: u64,
}

/// Names the vault entry that holds one identity's private key. It is derived
/// from the identity's catalog-local ID and is not secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyReference([u8; 32]);

impl KeyReference {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn for_identity(id: LocalIdentityId) -> Self {
        let mut bytes = [0; 32];
        bytes[..16].copy_from_slice(&id.incarnation);
        bytes[16..24].copy_from_slice(&id.sequence.to_be_bytes());
        bytes[24..].copy_from_slice(KEY_REFERENCE_TAG);
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Stable catalog-local identity binding. This selects an identity, never grants
/// lifecycle or service authority; each operation checks current authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityReference"))]
pub struct IdentityReference {
    pub id: LocalIdentityId,
    pub public_hash: IdentityHash,
}

/// Supplied by the embedding application's canonical command encoder. The core
/// ALSO retains and compares the complete command, so digest collisions cannot
/// change the command attached to a token. This is not a secret capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandDigest(pub [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityOperationToken"))]
pub struct OperationToken {
    pub incarnation: [u8; 16],
    pub sequence: u64,
    pub digest: CommandDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundedText<const BYTES: usize> {
    bytes: [u8; BYTES],
    length: usize,
}

impl<const BYTES: usize> BoundedText<BYTES> {
    pub fn new(text: &str) -> Result<Self, Fault> {
        if text.len() > BYTES || text.chars().any(char::is_control) {
            return Err(Fault::InvalidMetadata);
        }
        let mut result = Self {
            bytes: [0; BYTES],
            length: text.len(),
        };
        result.bytes[..text.len()].copy_from_slice(text.as_bytes());
        Ok(result)
    }

    pub fn as_str(&self) -> &str {
        // `new` copies a whole `&str`, so the first chunk is the entire text.
        self.bytes[..self.length]
            .utf8_chunks()
            .next()
            .map_or("", |chunk| chunk.valid())
    }
}

/// The owner's private name for an identity. Never empty.
pub type LocalLabel = BoundedText<LOCAL_LABEL_BYTES>;
/// The name an identity shows to others, for example in a contact card.
pub type PublishedName = BoundedText<PUBLISHED_NAME_BYTES>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityMetadata"))]
pub struct Metadata {
    local_label: LocalLabel,
    published_name: Option<PublishedName>,
}

impl Metadata {
    /// Rejects an empty local label and an empty published name; pass `None`
    /// for an identity that publishes no name.
    pub fn new(local_label: &str, published_name: Option<&str>) -> Result<Self, Fault> {
        if local_label.is_empty() || published_name.is_some_and(str::is_empty) {
            return Err(Fault::InvalidMetadata);
        }
        Ok(Self {
            local_label: BoundedText::new(local_label)?,
            published_name: published_name.map(BoundedText::new).transpose()?,
        })
    }

    pub fn local_label(&self) -> &str {
        self.local_label.as_str()
    }

    pub fn published_name(&self) -> Option<&str> {
        self.published_name.as_ref().map(BoundedText::as_str)
    }

    pub(crate) fn is_valid(&self) -> bool {
        !self.local_label.as_str().is_empty()
            && self
                .published_name
                .is_none_or(|name| !name.as_str().is_empty())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceSet<const SERVICES: usize> {
    pub entries: [Option<ServiceId>; SERVICES],
}

impl<const SERVICES: usize> ServiceSet<SERVICES> {
    pub const fn empty() -> Self {
        Self {
            entries: [None; SERVICES],
        }
    }

    pub fn new(services: &[ServiceId]) -> Result<Self, Fault> {
        if services.len() > SERVICES {
            return Err(Fault::CapacityExceeded);
        }
        let mut result = Self::empty();
        for (index, service) in services.iter().copied().enumerate() {
            if services[..index].contains(&service) {
                return Err(Fault::InvalidServices);
            }
            result.entries[index] = Some(service);
        }
        Ok(result)
    }

    pub fn iter(&self) -> impl Iterator<Item = ServiceId> + '_ {
        self.entries.iter().flatten().copied()
    }
}

/// An authoritative service-owner observation, never a UI progress projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(
    feature = "uniffi-bindings",
    uniffi(name = "IdentityServiceDependency")
)]
pub struct ServiceDependency {
    pub service: ServiceId,
    /// Revision of authoritative durable dependency facts, not transient runtime
    /// progress. Merely inspecting or quiescing an unchanged service must not
    /// increment this; changed accepted work/ownership/recovery facts must.
    pub revision: u64,
    pub pending_messages: u32,
    pub unsettled_control: u32,
    pub authority_count: u32,
    pub recovery_pending: bool,
    /// Includes draining admitted mutations, durable receive-key preservation,
    /// scoped ingress/egress shutdown and restoration before reopening ingress.
    pub quiescence_supported: bool,
}

impl ServiceDependency {
    pub const fn clear(service: ServiceId, revision: u64) -> Self {
        Self {
            service,
            revision,
            pending_messages: 0,
            unsettled_control: 0,
            authority_count: 0,
            recovery_pending: false,
            quiescence_supported: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DependencyReport<const SERVICES: usize> {
    pub entries: [Option<ServiceDependency>; SERVICES],
    pub complete: bool,
    /// Advisory only: this catalog never tears down infrastructure key owners.
    pub other_key_uses: u32,
}

impl<const SERVICES: usize> DependencyReport<SERVICES> {
    pub const fn empty() -> Self {
        Self {
            entries: [None; SERVICES],
            complete: true,
            other_key_uses: 0,
        }
    }

    /// Restore exact bounded slot placement when crossing an allocating native
    /// boundary. Reservations compare full commands, so sparse reports must not
    /// be compacted during inspection/replay.
    pub fn from_slots(
        entries: &[Option<ServiceDependency>],
        complete: bool,
        other_key_uses: u32,
    ) -> Result<Self, Fault> {
        if entries.len() > SERVICES {
            return Err(Fault::CapacityExceeded);
        }
        for (index, entry) in entries.iter().enumerate() {
            if let Some(entry) = entry {
                if entries[..index]
                    .iter()
                    .flatten()
                    .any(|prior| prior.service == entry.service)
                {
                    return Err(Fault::InvalidServices);
                }
            }
        }
        let mut report = Self::empty();
        report.entries[..entries.len()].copy_from_slice(entries);
        report.complete = complete;
        report.other_key_uses = other_key_uses;
        Ok(report)
    }

    pub fn new(entries: &[ServiceDependency], other_key_uses: u32) -> Result<Self, Fault> {
        if entries.len() > SERVICES {
            return Err(Fault::CapacityExceeded);
        }
        let mut report = Self::empty();
        report.other_key_uses = other_key_uses;
        for (index, entry) in entries.iter().copied().enumerate() {
            if entries[..index].iter().any(|e| e.service == entry.service) {
                return Err(Fault::InvalidServices);
            }
            report.entries[index] = Some(entry);
        }
        Ok(report)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityDesiredState"))]
pub enum DesiredState {
    Enabled,
    Paused,
    Retired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityTransitionTarget"))]
pub enum TransitionTarget {
    Enable,
    Pause,
    Retire,
    AddService(ServiceId),
    RemoveService(ServiceId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityGuard"))]
pub struct IdentityGuard {
    pub id: LocalIdentityId,
    pub public_hash: IdentityHash,
    pub lifecycle_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityMetadataGuard"))]
pub struct MetadataGuard {
    pub id: LocalIdentityId,
    pub public_hash: IdentityHash,
    pub metadata_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedTransition<const SERVICES: usize> {
    pub identity: IdentityGuard,
    pub target: TransitionTarget,
    pub review: DependencyReport<SERVICES>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityKeySource"))]
pub enum KeySource {
    Generate,
    Import { expected_hash: IdentityHash },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreateRequest<const SERVICES: usize> {
    pub source: KeySource,
    pub metadata: Metadata,
    pub services: ServiceSet<SERVICES>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command<const SERVICES: usize> {
    Create(CreateRequest<SERVICES>),
    Transition(PreparedTransition<SERVICES>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityServiceFailure"))]
pub enum ServiceFailure {
    CapacityExceeded,
    StorageUnavailable,
    Unavailable(u16),
}

impl fmt::Display for ServiceFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityExceeded => formatter.write_str("the service has no capacity left"),
            Self::StorageUnavailable => formatter.write_str("the service's storage is unavailable"),
            Self::Unavailable(code) => {
                write!(formatter, "the service is unavailable (code {code})")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityRetirementBlock"))]
pub enum RetirementBlock {
    ChangedDependencies,
    IncompleteReport,
    UnqualifiedService,
    RecoveryPending,
    AuthorityOwned,
    UnsettledControl,
    PendingMessages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityOperationResult"))]
pub enum OperationResult {
    Created {
        identity: LocalIdentityId,
    },
    Existing {
        identity: LocalIdentityId,
    },
    Enabled {
        identity: LocalIdentityId,
    },
    Paused {
        identity: LocalIdentityId,
    },
    Retired {
        identity: LocalIdentityId,
    },
    RetirementBlocked {
        identity: LocalIdentityId,
        reason: RetirementBlock,
    },
    ActivationFailed {
        identity: LocalIdentityId,
        reason: ServiceFailure,
    },
    ServiceAdded {
        identity: LocalIdentityId,
        service: ServiceId,
    },
    ServiceRemoved {
        identity: LocalIdentityId,
        service: ServiceId,
    },
    ServiceRemovalBlocked {
        identity: LocalIdentityId,
        service: ServiceId,
        reason: RetirementBlock,
    },
    /// A reservation was cancelled before it started.
    Cancelled,
    /// A creation was abandoned while waiting for its key; no identity exists.
    Abandoned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityOperationState"))]
pub enum OperationState {
    Reserved,
    AwaitingKey,
    Transitioning,
    Completed(OperationResult),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationRecord<const SERVICES: usize> {
    pub token: OperationToken,
    pub command: Command<SERVICES>,
    pub state: OperationState,
    /// A duplicate import may have durably written a new vault reference before
    /// learning that another publication won. It is never silently erased. This
    /// fence prevents pruning until the adapter durably accounts for that key.
    pub unpublished_key: Option<KeyReference>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityTransitionPhase"))]
pub enum TransitionPhase {
    Activating,
    Quiescing,
    ActivationCleanup(ServiceFailure),
    InitializingService,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(
    feature = "uniffi-bindings",
    uniffi(name = "IdentityPendingTransition")
)]
pub struct PendingTransition {
    pub operation: OperationToken,
    pub target: TransitionTarget,
    pub phase: TransitionPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityRecord<const SERVICES: usize> {
    pub id: LocalIdentityId,
    pub public_hash: IdentityHash,
    pub key_reference: KeyReference,
    pub metadata: Metadata,
    pub metadata_revision: u64,
    pub lifecycle_revision: u64,
    pub desired: DesiredState,
    /// Immutable creation provenance, independent of later configuration changes.
    pub initial_services: ServiceSet<SERVICES>,
    pub services: ServiceSet<SERVICES>,
    pub pending: Option<PendingTransition>,
    /// Reserved per-identity journal capacity for partial runtime restoration.
    /// This is independent of operation-result slots and never consumes one.
    pub recovery_cleanup: Option<ServiceFailure>,
}

impl<const SERVICES: usize> IdentityRecord<SERVICES> {
    pub const fn reference(&self) -> IdentityReference {
        IdentityReference {
            id: self.id,
            public_hash: self.public_hash,
        }
    }

    pub fn guard(&self) -> IdentityGuard {
        IdentityGuard {
            id: self.id,
            public_hash: self.public_hash,
            lifecycle_revision: self.lifecycle_revision,
        }
    }

    pub fn metadata_guard(&self) -> MetadataGuard {
        MetadataGuard {
            id: self.id,
            public_hash: self.public_hash,
            metadata_revision: self.metadata_revision,
        }
    }
}

/// The whole durable state of one identity catalog.
///
/// The caller places two of these buffers for the coordinator, so this type is
/// not `Copy`: a mutation copies straight into the caller's staging buffer.
/// `session` counts coordinator opens; it is durable so that tickets and
/// admission guards issued before an open are stale after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize> {
    pub(crate) format: u16,
    pub(crate) incarnation: [u8; 16],
    pub(crate) revision: u64,
    pub(crate) session: u64,
    pub(crate) issued_sequence: u64,
    pub(crate) completed_floor: u64,
    pub(crate) identities: [Option<IdentityRecord<SERVICES>>; IDENTITIES],
    pub(crate) operations: [Option<OperationRecord<SERVICES>>; OPERATIONS],
}

/// Mutable access to every field of a [`Catalog`], only inside
/// [`Catalog::overwrite`].
pub struct CatalogFields<
    'a,
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
> {
    pub format: &'a mut u16,
    pub incarnation: &'a mut [u8; 16],
    pub revision: &'a mut u64,
    pub session: &'a mut u64,
    pub issued_sequence: &'a mut u64,
    pub completed_floor: &'a mut u64,
    pub identities: &'a mut [Option<IdentityRecord<SERVICES>>; IDENTITIES],
    pub operations: &'a mut [Option<OperationRecord<SERVICES>>; OPERATIONS],
}

/// Why [`Catalog::overwrite`] left its buffer unloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverwriteError<E> {
    /// The fill function failed.
    Fill(E),
    /// The filled catalog failed validation.
    Invalid(Fault),
}

impl<E: fmt::Display> fmt::Display for OverwriteError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fill(error) => write!(formatter, "cannot fill the catalog: {error}"),
            Self::Invalid(fault) => write!(formatter, "filled catalog is invalid: {fault}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> core::error::Error for OverwriteError<E> {}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    Catalog<IDENTITIES, OPERATIONS, SERVICES>
{
    /// A new, empty catalog. The incarnation must be fresh random bytes, never
    /// reused after data loss; all zeros is rejected.
    pub fn new(incarnation: [u8; 16]) -> Result<Self, Fault> {
        if incarnation == [0; 16] {
            return Err(Fault::InvalidIncarnation);
        }
        Ok(Self {
            format: CATALOG_FORMAT,
            incarnation,
            ..Self::unloaded()
        })
    }

    /// A buffer to load into. It fails validation, and grants nothing, until
    /// `Storage::load`, [`Catalog::copy_from`] or [`Catalog::overwrite`] fills it.
    pub const fn unloaded() -> Self {
        Self {
            format: 0,
            incarnation: [0; 16],
            revision: 0,
            session: 0,
            issued_sequence: 0,
            completed_floor: 0,
            identities: [None; IDENTITIES],
            operations: [None; OPERATIONS],
        }
    }

    /// Replace this buffer in place, for example while decoding, then validate
    /// it. On any error the buffer is left unloaded.
    pub fn overwrite<E>(
        &mut self,
        fill: impl FnOnce(&mut CatalogFields<'_, IDENTITIES, OPERATIONS, SERVICES>) -> Result<(), E>,
    ) -> Result<(), OverwriteError<E>> {
        let filled = fill(&mut CatalogFields {
            format: &mut self.format,
            incarnation: &mut self.incarnation,
            revision: &mut self.revision,
            session: &mut self.session,
            issued_sequence: &mut self.issued_sequence,
            completed_floor: &mut self.completed_floor,
            identities: &mut self.identities,
            operations: &mut self.operations,
        });
        let result = match filled {
            Ok(()) => crate::validate_catalog(self).map_err(OverwriteError::Invalid),
            Err(error) => Err(OverwriteError::Fill(error)),
        };
        if result.is_err() {
            self.clear();
        }
        result
    }

    fn clear(&mut self) {
        self.format = 0;
        self.incarnation = [0; 16];
        self.revision = 0;
        self.session = 0;
        self.issued_sequence = 0;
        self.completed_floor = 0;
        self.identities.fill(None);
        self.operations.fill(None);
    }

    pub const fn format(&self) -> u16 {
        self.format
    }

    pub const fn incarnation(&self) -> [u8; 16] {
        self.incarnation
    }

    pub const fn revision(&self) -> u64 {
        self.revision
    }

    pub const fn session(&self) -> u64 {
        self.session
    }

    pub const fn issued_sequence(&self) -> u64 {
        self.issued_sequence
    }

    pub const fn completed_floor(&self) -> u64 {
        self.completed_floor
    }

    /// Every identity slot, in storage order, including empty ones.
    pub const fn identity_slots(&self) -> &[Option<IdentityRecord<SERVICES>>; IDENTITIES] {
        &self.identities
    }

    /// Every operation slot, in storage order, including empty ones.
    pub const fn operation_slots(&self) -> &[Option<OperationRecord<SERVICES>>; OPERATIONS] {
        &self.operations
    }

    pub fn identities(&self) -> impl Iterator<Item = &IdentityRecord<SERVICES>> {
        self.identities.iter().flatten()
    }

    pub fn operations(&self) -> impl Iterator<Item = &OperationRecord<SERVICES>> {
        self.operations.iter().flatten()
    }

    pub fn copy_from(&mut self, source: &Self) {
        self.format = source.format;
        self.incarnation = source.incarnation;
        self.revision = source.revision;
        self.session = source.session;
        self.issued_sequence = source.issued_sequence;
        self.completed_floor = source.completed_floor;
        self.identities.copy_from_slice(&source.identities);
        self.operations.copy_from_slice(&source.operations);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectKind {
    PublishKey,
    Activate,
    Quiesce,
    Restore,
    RestoreCleanup,
    InitializeService,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectTicket {
    pub operation: Option<OperationToken>,
    pub identity: LocalIdentityId,
    pub session: u64,
    pub lifecycle_revision: u64,
    pub kind: EffectKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action<const SERVICES: usize> {
    /// Explicitly initialize or reconcile durable state for an absent service.
    /// The stable operation identifies this preparation across process sessions.
    /// Do not activate workers or retain live resources after the driver returns.
    InitializeService {
        ticket: EffectTicket,
        identity: IdentityGuard,
        key_reference: KeyReference,
        service: ServiceId,
    },
    /// Idempotently create/import this reference or reopen its existing key.
    /// Never generate a replacement on an uncertain result; verify durability
    /// and the key-derived public hash before acknowledgement.
    PublishKey {
        ticket: EffectTicket,
        key_reference: KeyReference,
        source: KeySource,
    },
    /// Preflight all resources; restore retained receive state before ingress.
    /// On any failure call `activation_failed`, then perform scoped cleanup.
    Activate {
        ticket: EffectTicket,
        identity: IdentityGuard,
        key_reference: KeyReference,
        services: ServiceSet<SERVICES>,
    },
    /// Fence admissions and drain prior mutations before reporting dependencies.
    /// Stop only this identity's application services, never the host or vault.
    Quiesce {
        ticket: EffectTicket,
        identity: IdentityGuard,
        services: ServiceSet<SERVICES>,
    },
}

impl<const SERVICES: usize> Action<SERVICES> {
    pub fn ticket(&self) -> EffectTicket {
        match self {
            Self::InitializeService { ticket, .. }
            | Self::PublishKey { ticket, .. }
            | Self::Activate { ticket, .. }
            | Self::Quiesce { ticket, .. } => *ticket,
        }
    }
}

/// Trusted domain witness: its current supported schema and immutable identity
/// binding are durably prepared, and the preparation retains no live resources.
/// A driver may return this only after actual storage completion, never merely
/// queueing work. Ordinary activation/reopen must not initialize missing state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitializedService {
    pub ticket: EffectTicket,
    pub service: ServiceId,
}

/// Trusted adapter witness, not a proof checked by this non-cryptographic core.
/// The adapter must read/verify the durable key, not an in-memory generated key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedKey {
    pub key_reference: KeyReference,
    pub public_hash: IdentityHash,
}

/// The kind of work a caller asks [`Coordinator::admit`](crate::Coordinator::admit)
/// to allow for one identity. Each class needs a different lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionClass {
    /// Reading records the identity already produced.
    History,
    /// Only exact-result lookup/settlement of previously admitted records. The
    /// service must verify that durable record ownership; never fresh execution.
    Recovery,
    /// Private local contacts, drafts and settings only. Durable publication,
    /// enrollment and other eventual network work use `ServiceMutation`, even
    /// when their immediate implementation is just a local database insertion.
    LocalMutation,
    /// Explicit scoped contact-card signing, without service activation.
    OfflineSigning,
    /// Fresh durable service work such as publication/enrollment. Enabled is
    /// required, but transport need not be ready; the service separately checks
    /// its durable-store readiness before accepting offline intent.
    ServiceMutation,
    /// Sending or receiving on the network as this identity. Needs an enabled
    /// identity whose runtime is ready.
    Network,
}

/// Permission for one class of work by one identity, valid for one catalog
/// session. Recheck it with `validate_admission` before each effect: a later
/// lifecycle change or a reload makes it stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionGuard {
    pub identity: IdentityGuard,
    pub session: u64,
    pub class: AdmissionClass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityRuntimeStatus"))]
pub enum RuntimeStatus {
    Starting,
    Running,
    Stopping,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityFault"))]
pub enum Fault {
    /// A storage write failed or may have committed; reload before anything else.
    Poisoned,
    /// A loaded or decoded catalog failed validation.
    InvalidCatalog,
    /// The coordinator's own state broke an invariant. This is a bug.
    Invariant,
    /// A catalog incarnation must not be all zeros.
    InvalidIncarnation,
    InvalidMetadata,
    InvalidServices,
    InvalidTransition,
    CapacityExceeded,
    Exhausted,
    UnknownIdentity,
    IdentityChanged,
    StaleLifecycle,
    StaleMetadata,
    StaleSession,
    StaleEffect,
    InvalidToken,
    ReplayExpired,
    UnknownOperation,
    CommandMismatch,
    AlreadyStarted,
    NotAwaitingKey,
    Busy,
    Retired,
    Paused,
    RuntimeUnavailable,
    InvalidReport,
    IncompleteReport,
    UnqualifiedService,
    KeyMismatch,
    CannotPrunePending,
    UnaccountedKey,
    InvalidPruneFloor,
}

impl fmt::Display for Fault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Poisoned => "the coordinator must reload its catalog after a storage failure",
            Self::InvalidCatalog => "the stored catalog failed validation",
            Self::Invariant => "the coordinator's state broke an internal invariant",
            Self::InvalidIncarnation => "the catalog incarnation is all zeros",
            Self::InvalidMetadata => "the identity label or published name is empty, too long or contains control characters",
            Self::InvalidServices => "the service set has duplicates or names an unknown service",
            Self::InvalidTransition => "the transition target is not allowed for this operation",
            Self::CapacityExceeded => "the catalog has no free slot for this request",
            Self::Exhausted => "a catalog counter would overflow",
            Self::UnknownIdentity => "no identity with this ID exists in the catalog",
            Self::IdentityChanged => "the identity's public hash no longer matches",
            Self::StaleLifecycle => "the identity's lifecycle changed since this guard was issued",
            Self::StaleMetadata => "the identity's metadata changed since this guard was issued",
            Self::StaleSession => "the ticket belongs to an earlier coordinator session",
            Self::StaleEffect => "the effect ticket no longer matches the pending action",
            Self::InvalidToken => "the operation token belongs to another catalog or is malformed",
            Self::ReplayExpired => "the operation was pruned and can no longer be replayed",
            Self::UnknownOperation => "no operation with this token exists in the catalog",
            Self::CommandMismatch => "the command does not match the command recorded for this token",
            Self::AlreadyStarted => "the operation has already started and cannot be cancelled",
            Self::NotAwaitingKey => "the operation is not a creation waiting for its key",
            Self::Busy => "the identity already has a transition in progress",
            Self::Retired => "the identity is retired",
            Self::Paused => "the identity is paused",
            Self::RuntimeUnavailable => "the identity's runtime is not running",
            Self::InvalidReport => "the dependency report does not match the identity's services",
            Self::IncompleteReport => "the dependency report is incomplete",
            Self::UnqualifiedService => "a service cannot confirm that it has quiesced",
            Self::KeyMismatch => "the published key does not match the expected identity",
            Self::CannotPrunePending => "an operation in the pruned range has not completed",
            Self::UnaccountedKey => "an operation in the pruned range still holds an unaccounted key",
            Self::InvalidPruneFloor => "the prune floor is outside the issued range",
        })
    }
}

impl core::error::Error for Fault {}

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Fault(Fault),
    /// The storage adapter failed. The write may still have committed.
    Storage(E),
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault(fault) => fault.fmt(formatter),
            Self::Storage(error) => write!(formatter, "catalog storage failed: {error}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> core::error::Error for Error<E> {}

impl<E> From<Fault> for Error<E> {
    fn from(value: Fault) -> Self {
        Self::Fault(value)
    }
}
