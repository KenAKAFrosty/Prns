//! The runtime's options as foreign records. Counts and sizes arrive as fixed
//! integers and durations as milliseconds; the conversion refuses a value the
//! runtime's type cannot hold, and the runtime checks the rest.
use crate::error::{ServiceOption, ServiceRuntimeError};
use crate::{group, identity_runtime};
use prns_groups_reticulum as transport;
use prns_service_runtime as runtime;
use std::{num::NonZeroUsize, time::Duration};

/// Whether `open` makes a new directory or opens an existing one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceOpenMode {
    /// Create the directory. Opening fails if it already exists.
    CreateNew,
    /// Open a directory an earlier runtime created.
    OpenExisting,
}
impl From<ServiceOpenMode> for runtime::OpenMode {
    fn from(mode: ServiceOpenMode) -> Self {
        match mode {
            ServiceOpenMode::CreateNew => Self::CreateNew,
            ServiceOpenMode::OpenExisting => Self::OpenExisting,
        }
    }
}

/// Which identities resume when a host starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceStartupRecovery {
    /// Leave every identity as it is until a client asks to recover it.
    Dormant,
    /// On every host start, recover the identities that are enabled or have
    /// unfinished lifecycle work. This schedules the work; it does not wait
    /// for activation.
    RecoverCurrent,
}
impl From<ServiceStartupRecovery> for runtime::StartupRecovery {
    fn from(recovery: ServiceStartupRecovery) -> Self {
        match recovery {
            ServiceStartupRecovery::Dormant => Self::Dormant,
            ServiceStartupRecovery::RecoverCurrent => Self::RecoverCurrent,
        }
    }
}

/// How often an identity announces its group destinations when it has no
/// saved setting of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ServiceAnnouncePolicy {
    ManualOnly,
    /// Between one minute and 366 days, with up to 25% added jitter.
    Every {
        millis: u64,
    },
}
impl From<ServiceAnnouncePolicy> for runtime::AnnouncePolicy {
    fn from(policy: ServiceAnnouncePolicy) -> Self {
        match policy {
            ServiceAnnouncePolicy::ManualOnly => Self::ManualOnly,
            ServiceAnnouncePolicy::Every { millis } => Self::Every(Duration::from_millis(millis)),
        }
    }
}

/// Whether group services initialized from now on keep a durable history.
#[cfg(feature = "archive")]
#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum ServiceGroupArchive {
    Off,
    Keep { limits: group::archive::Limits },
}
#[cfg(feature = "archive")]
impl From<ServiceGroupArchive> for runtime::GroupArchive {
    fn from(archive: ServiceGroupArchive) -> Self {
        match archive {
            ServiceGroupArchive::Off => Self::Off,
            ServiceGroupArchive::Keep { limits } => Self::Keep(limits),
        }
    }
}

/// Saved connection profiles to bind to every host the runtime starts. The
/// caller keeps owning the profile store.
#[cfg(feature = "connections")]
#[derive(Clone, uniffi::Enum)]
pub enum ServiceSavedConnections {
    Off,
    Bind {
        profiles: std::sync::Arc<crate::host::ConnectionProfiles>,
    },
}
#[cfg(feature = "connections")]
impl From<ServiceSavedConnections> for runtime::SavedConnections {
    fn from(connections: ServiceSavedConnections) -> Self {
        match connections {
            ServiceSavedConnections::Off => Self::Off,
            ServiceSavedConnections::Bind { profiles } => Self::Bind(profiles.owner()),
        }
    }
}

/// The limits of each identity's group carrier on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ServiceCarrierOptions {
    /// Host operations one identity's carrier may run at once.
    pub operations: u32,
    /// Outgoing links one identity's carrier may hold, from 1 to 256.
    pub outgoing_links: u32,
    pub sync_frame_bytes: u32,
    pub sync_page_items: u32,
    pub sync_peers: u32,
    pub sync_inbound_jobs: u32,
    pub sync_timeout_millis: u64,
    pub enrollment_frame_bytes: u32,
    pub enrollment_inbound_jobs: u32,
    pub enrollment_timeout_millis: u64,
}

/// Everything fixed when the runtime opens. The runtime checks every option
/// before it touches the filesystem.
#[derive(Clone, uniffi::Record)]
pub struct ServiceRuntimeOptions {
    pub startup_recovery: ServiceStartupRecovery,
    /// Identity commands that can wait in the storage worker's queue.
    pub queue_capacity: u32,
    pub identity_budget: identity_runtime::Budget,
    /// The cache of each identity's database, at least 1 MiB.
    pub cache_bytes_per_identity: u64,
    /// The bound for all identity caches together.
    pub total_cache_bytes: u64,
    pub group_client: group::ClientLimits,
    /// Validated group namespaces kept in memory per identity.
    pub validation_cache_entries: u32,
    pub retention: group::retained::Limits,
    pub catalog: group::enrollment::CatalogLimits,
    #[cfg(feature = "archive")]
    pub archive: ServiceGroupArchive,
    pub carrier: ServiceCarrierOptions,
    pub sync_policy: group::SyncPolicy,
    pub announce: ServiceAnnouncePolicy,
    #[cfg(feature = "connections")]
    pub connections: ServiceSavedConnections,
}

fn too_large(option: ServiceOption, name: &str) -> ServiceRuntimeError {
    ServiceRuntimeError::invalid(option, format!("{name} does not fit this platform's usize"))
}

fn count(value: u32, option: ServiceOption, name: &str) -> Result<usize, ServiceRuntimeError> {
    usize::try_from(value).map_err(|_| too_large(option, name))
}

fn nonzero(
    value: u32,
    option: ServiceOption,
    name: &str,
) -> Result<NonZeroUsize, ServiceRuntimeError> {
    NonZeroUsize::new(count(value, option, name)?)
        .ok_or_else(|| ServiceRuntimeError::invalid(option, format!("{name} is zero")))
}

fn bytes(value: u64, name: &str) -> Result<usize, ServiceRuntimeError> {
    usize::try_from(value).map_err(|_| too_large(ServiceOption::Caches, name))
}

impl ServiceCarrierOptions {
    fn native(self) -> Result<runtime::CarrierOptions, ServiceRuntimeError> {
        let carrier = |value, name| count(value, ServiceOption::Carrier, name);
        Ok(runtime::CarrierOptions {
            operations: carrier(self.operations, "operations")?,
            outgoing_links: carrier(self.outgoing_links, "outgoing_links")?,
            sync: transport::Limits {
                max_frame_bytes: carrier(self.sync_frame_bytes, "sync_frame_bytes")?,
                max_page_items: carrier(self.sync_page_items, "sync_page_items")?,
                max_peers: carrier(self.sync_peers, "sync_peers")?,
                inbound_jobs: carrier(self.sync_inbound_jobs, "sync_inbound_jobs")?,
                exchange_timeout: Duration::from_millis(self.sync_timeout_millis),
            },
            enrollment: transport::enrollment::Limits {
                max_frame_bytes: carrier(self.enrollment_frame_bytes, "enrollment_frame_bytes")?,
                inbound_jobs: carrier(self.enrollment_inbound_jobs, "enrollment_inbound_jobs")?,
                exchange_timeout: Duration::from_millis(self.enrollment_timeout_millis),
            },
        })
    }
}

impl ServiceRuntimeOptions {
    pub(crate) fn native(self) -> Result<runtime::RuntimeOptions, ServiceRuntimeError> {
        Ok(runtime::RuntimeOptions {
            startup_recovery: self.startup_recovery.into(),
            queue_capacity: nonzero(
                self.queue_capacity,
                ServiceOption::Identities,
                "queue_capacity",
            )?,
            identity_budget: self.identity_budget,
            cache_bytes_per_identity: bytes(
                self.cache_bytes_per_identity,
                "cache_bytes_per_identity",
            )?,
            total_cache_bytes: bytes(self.total_cache_bytes, "total_cache_bytes")?,
            group_client: self.group_client,
            validation_cache_entries: nonzero(
                self.validation_cache_entries,
                ServiceOption::Groups,
                "validation_cache_entries",
            )?,
            retention: self.retention,
            catalog: self.catalog,
            #[cfg(feature = "archive")]
            archive: self.archive.into(),
            carrier: self.carrier.native()?,
            sync_policy: self.sync_policy,
            announce: self.announce.into(),
            #[cfg(feature = "connections")]
            connections: self.connections.into(),
        })
    }
}
