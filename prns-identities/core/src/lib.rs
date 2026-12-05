//! An allocation-free catalog of local Reticulum identities and the state
//! machine that changes it.
//!
//! The crate owns no keys, runtime, network, clock or filesystem. The
//! [`Coordinator`] plans each external effect (publish a key, activate or
//! quiesce an identity's services) as an [`Action`] with an [`EffectTicket`];
//! an adapter performs the effect and acknowledges its verified durable result.
//! Any storage error fences the coordinator until it reloads. The caller places
//! the working and staging [`Catalog`] buffers.
#![no_std]
#![forbid(unsafe_code)]

mod api_error;
mod coordinator;
mod model;

pub use api_error::{ApiError, CreationFailure, RuntimeFailure, StorageFailure, SubmissionFailure};
pub use coordinator::{validate_catalog, validate_create_request, Coordinator, Storage};
pub use model::{
    Action, AdmissionClass, AdmissionGuard, BoundedText, Catalog, CatalogFields, Command,
    CommandDigest, CreateRequest, DependencyReport, DesiredState, EffectKind, EffectTicket, Error,
    Fault, IdentityGuard, IdentityRecord, IdentityReference, InitializedService, KeyReference,
    KeySource, LocalIdentityId, LocalLabel, Metadata, MetadataGuard, OperationRecord,
    OperationResult, OperationState, OperationToken, OverwriteError, PendingTransition,
    PreparedTransition, PublishedName, RetirementBlock, RuntimeStatus, ServiceDependency,
    ServiceFailure, ServiceId, ServiceSet, TransitionPhase, TransitionTarget, VerifiedKey,
    CATALOG_FORMAT, LOCAL_LABEL_BYTES, PUBLISHED_NAME_BYTES,
};
pub use prns_core::identity::IdentityHash;
