//! The identity API shared by Rust callers and the generated bindings.
//!
//! Its types mirror the allocation-free types in `prns_identities_core`, with
//! `Vec` in place of fixed-capacity collections. Converting to a core type
//! fails if a collection exceeds the owner's capacity; nothing is truncated.
pub(crate) mod client;
mod error;
mod model;

pub use crate::creation::{CreateOutcome, CreateRequestId, CreateRequestScope};
pub use client::{
    CreateKey, IdentityCatalogClient, IdentityClient, IdentityJob, ImportKey, SubmitIdentityJob,
};
pub(crate) use error::owner_error;
pub use model::{
    Command, CreateRequest, DependencyReport, IdentityRecord, OperationRecord, PreparedTransition,
    Snapshot,
};
pub use prns_identities_core::{
    ApiError, CommandDigest, CreationFailure, DesiredState, Fault, IdentityGuard, IdentityHash,
    IdentityReference, KeyReference, KeySource, LocalIdentityId, Metadata, MetadataGuard,
    OperationResult, OperationState, OperationToken, PendingTransition, RetirementBlock,
    RuntimeFailure, RuntimeStatus, ServiceDependency, ServiceFailure, ServiceId, StorageFailure,
    SubmissionFailure, TransitionPhase, TransitionTarget,
};

#[cfg(test)]
mod tests;
