//! Runs the PRNS identity catalog and the group service on one storage worker,
//! and starts and stops a host for them.
//!
//! [`ServiceRuntime`] is the only owner. It opens local data first, then
//! starts networking on request, and closes everything in one place. The
//! README describes the lifecycle and the entry points.
#![forbid(unsafe_code)]

// Compiles the README's example with the crate's doc-tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExample;

mod groups;
mod runtime;
mod stores;
mod worker;

pub use groups::network::{GroupServiceError, GroupUnavailableReason};
pub use groups::GROUP_SERVICE;
pub use prns_host::HostConfig;
pub use prns_host_runtime::HostEmbedding;
#[cfg(feature = "archive")]
pub use runtime::GroupArchive;
#[cfg(feature = "connections")]
pub use runtime::SavedConnections;
pub use runtime::{
    AnnouncePolicy, CarrierOptions, CleanupFailure, CleanupRetry, CloseCompletion, CloseError,
    IdentityDiagnostic, InvalidOptions, LocalStatus, LocalUnavailable, NetworkChange, NetworkError,
    NetworkGeneration, NetworkStart, NetworkStatus, NetworkUnavailable, Networking, OpenError,
    OpenMode, RuntimeOptions, RuntimeStatus, ServiceRuntime, StartNetworkingError, StartupRecovery,
    StopNetworkingError,
};
pub use worker::CatalogError;

/// How many identities one runtime holds.
pub const MAX_IDENTITIES: usize = 4;
/// Catalog operation slots, for the identity catalog's capacity.
pub(crate) const OPERATIONS: usize = 32;
/// Services per identity, for the identity catalog's capacity.
pub(crate) const SERVICES: usize = 4;
/// Key leases the identity owner can hand out at once.
pub(crate) const LEASES: usize = 16;
