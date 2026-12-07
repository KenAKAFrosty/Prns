//! Swift and Kotlin bindings for `prns-service-runtime`. They open the runtime,
//! report its status and hand out the identity, group and host clients those
//! crates already export. Options, status and errors are flat records here;
//! the runtime's own types stay in Rust.
#![forbid(unsafe_code)]

mod error;
mod options;
mod service;
mod status;
#[cfg(test)]
mod tests;

pub use error::{
    ServiceCleanupFailure, ServiceIoOperation, ServiceNetworkFailure, ServiceOpenFailure,
    ServiceOption, ServiceRuntimeError, MAX_DETAIL_BYTES,
};
#[cfg(feature = "archive")]
pub use options::ServiceGroupArchive;
#[cfg(feature = "connections")]
pub use options::ServiceSavedConnections;
pub use options::{
    ServiceAnnouncePolicy, ServiceCarrierOptions, ServiceOpenMode, ServiceRuntimeOptions,
    ServiceStartupRecovery,
};
pub use service::{
    group_service, ServiceNetworkStart, ServiceNetworking, ServiceRuntime, ServiceRuntimeClose,
    ServiceRuntimeNetworkChange,
};
pub use status::{
    ServiceCleanupRetry, ServiceIdentityDiagnostic, ServiceLocalStatus, ServiceNetworkStatus,
    ServiceRuntimeStatus,
};

// The crates whose types the bindings use. An image re-exports each one's
// scaffolding through these paths, so it links exactly these versions.
pub use prns_groups as group;
pub use prns_groups_core as group_core;
pub use prns_groups_service as group_service;
pub use prns_groups_store_redb as group_store_redb;
pub use prns_host_uniffi as host;
pub use prns_identities as identity;
pub use prns_identities_core as identity_core;
pub use prns_identities_runtime as identity_runtime;
pub use prns_identities_uniffi as identities;
/// The Rust runtime, for callers that open it with their own embedding and
/// wrap it with [`ServiceRuntime::from_runtime`].
pub use prns_service_runtime as runtime;

uniffi::setup_scaffolding!();
