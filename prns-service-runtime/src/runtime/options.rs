//! What the caller chooses when the runtime opens and when networking starts.
use crate::groups::network::{CarrierLimits, DriverOptions};
use crate::groups::GroupLimits;
use crate::stores::StoreOptions;
use crate::worker::WorkerOptions;
use crate::{GroupServiceError, LEASES, MAX_IDENTITIES, OPERATIONS, SERVICES};
use prns_groups as groups;
use prns_groups_reticulum as transport;
#[cfg(feature = "connections")]
use prns_host_runtime::connections::ProfileOwner;
use prns_host_runtime::HostEmbedding;
use prns_identities::{announces, owned};
use std::{num::NonZeroUsize, time::Duration};

/// Whether the runtime makes a new directory or opens an existing one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Create the directory. Opening fails if it already exists.
    CreateNew,
    /// Open a directory an earlier runtime created.
    OpenExisting,
}

/// Whether networking starts as soon as local data is open.
// Built once per open; boxing the host configuration would only add an
// allocation to the caller's code.
#[allow(clippy::large_enum_variant)]
pub enum Networking {
    /// Open local data only. Start networking later with
    /// [`ServiceRuntime::start_networking`](crate::ServiceRuntime::start_networking).
    Offline,
    /// Start this host once local data is open.
    Start(NetworkStart),
}

/// One host start. The runtime consumes the configuration and the embedding;
/// each later start needs fresh ones.
///
/// The runtime takes the host's application-event stream for the group
/// endpoints. A callback in `embedding.on_event` still receives every event,
/// after the runtime has routed it, but the host no longer queues application
/// events for other readers.
pub struct NetworkStart {
    pub host: prns_host::HostConfig,
    pub embedding: HostEmbedding,
}

/// Which identities resume when a host starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupRecovery {
    /// Leave every identity as it is until a client asks to recover it.
    Dormant,
    /// On every host start, recover the identities whose saved state is
    /// Enabled or that have unfinished lifecycle work. This schedules the
    /// work; it does not wait for activation or for peers.
    RecoverCurrent,
}

/// How often an identity announces its group destinations when it has no
/// saved setting of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnouncePolicy {
    /// Announce only when a client asks.
    ManualOnly,
    /// Announce at startup and then at this interval, with up to 25% added
    /// jitter. The interval must be between one minute and 366 days.
    Every(Duration),
}
impl AnnouncePolicy {
    fn interval(self) -> Result<announces::Interval, InvalidOptions> {
        let interval = match self {
            Self::ManualOnly => announces::Interval::Manual,
            Self::Every(period) => {
                let millis = u64::try_from(period.as_millis())
                    .map_err(|_| InvalidOptions::AnnounceInterval)?;
                announces::Interval::Every(announces::Millis::new(millis))
            }
        };
        announces::Settings { interval }
            .validate()
            .map_err(|_| InvalidOptions::AnnounceInterval)?;
        Ok(interval)
    }
}

/// Whether group services initialized from now on keep a durable history.
/// A group service keeps the choice it was initialized with.
#[cfg(feature = "archive")]
#[derive(Clone, Copy, Debug)]
pub enum GroupArchive {
    Off,
    Keep(groups::archive::Limits),
}

/// Saved connection profiles to bind to every host the runtime starts.
#[cfg(feature = "connections")]
#[derive(Clone)]
pub enum SavedConnections {
    Off,
    /// The caller keeps owning the profile store. The runtime binds it to each
    /// host it starts and unbinds it before the host stops.
    Bind(std::sync::Arc<ProfileOwner>),
}

/// The limits of each identity's group carrier on the host. The transport
/// checks its own frame, queue and deadline limits.
#[derive(Clone, Copy, Debug)]
pub struct CarrierOptions {
    /// Host operations one identity's carrier may run at once.
    pub operations: usize,
    /// Outgoing links one identity's carrier may hold, from 1 to 256.
    pub outgoing_links: usize,
    pub sync: transport::Limits,
    pub enrollment: transport::enrollment::Limits,
}

/// Everything fixed when the runtime opens.
#[derive(Clone)]
pub struct RuntimeOptions {
    pub startup_recovery: StartupRecovery,
    /// Identity commands that can wait in the storage worker's queue.
    pub queue_capacity: NonZeroUsize,
    /// The service resources that active identities may hold.
    pub identity_budget: prns_identities_runtime::Budget,
    /// The redb cache of each identity's database, at least 1 MiB.
    pub cache_bytes_per_identity: usize,
    /// The bound for all identity caches together. It must cover
    /// `MAX_IDENTITIES` caches.
    pub total_cache_bytes: usize,
    pub group_client: groups::ClientLimits,
    /// Validated group namespaces kept in memory per identity. It does not
    /// limit how many groups are stored; an evicted namespace is validated
    /// again when it is next used.
    pub validation_cache_entries: NonZeroUsize,
    pub retention: groups::retained::Limits,
    pub catalog: groups::enrollment::CatalogLimits,
    #[cfg(feature = "archive")]
    pub archive: GroupArchive,
    pub carrier: CarrierOptions,
    pub sync_policy: groups::SyncPolicy,
    pub announce: AnnouncePolicy,
    #[cfg(feature = "connections")]
    pub connections: SavedConnections,
}

/// Which option is invalid. The runtime checks every option before it
/// touches the filesystem.
#[derive(Debug, thiserror::Error)]
pub enum InvalidOptions {
    #[error("the identity queue capacity or budget exceeds the catalog's limits")]
    Identities,
    #[error("the per-identity cache is below 1 MiB, or the caches exceed the total")]
    Caches,
    #[error("the group limits are invalid")]
    Groups(#[source] groups::Error),
    #[error("the carrier options are invalid")]
    Carrier(#[source] GroupServiceError),
    #[error("the announce interval is outside one minute to 366 days")]
    AnnounceInterval,
}

impl RuntimeOptions {
    pub(super) fn checked(&self) -> Result<WorkerOptions, InvalidOptions> {
        let identities = owned::Options {
            queue_capacity: self.queue_capacity,
            budget: self.identity_budget,
        };
        identities
            .validate::<MAX_IDENTITIES, OPERATIONS, SERVICES, LEASES>()
            .map_err(|_| InvalidOptions::Identities)?;
        let stores = StoreOptions {
            per_identity: prns_storage::database::Options {
                cache_bytes: self.cache_bytes_per_identity,
            },
            total_cache_bytes: self.total_cache_bytes,
        }
        .validate()
        .map_err(|_| InvalidOptions::Caches)?;
        let carrier = |error| InvalidOptions::Carrier(GroupServiceError::from(error));
        let driver = DriverOptions {
            carrier: CarrierLimits {
                operations: self.carrier.operations,
                outgoing_links: self.carrier.outgoing_links,
                sync: self.carrier.sync,
                enrollment: self.carrier.enrollment,
            },
            policy: self.sync_policy,
            announce_interval: self.announce.interval()?,
        }
        .validate()
        .map_err(carrier)?;
        driver
            .check_client_limits(self.group_client)
            .map_err(carrier)?;
        let groups = GroupLimits {
            retention: self.retention,
            catalog: self.catalog,
            validation_cache_entries: self.validation_cache_entries,
            #[cfg(feature = "archive")]
            archive: self.archive,
            profile_support: driver.profile_support().map_err(carrier)?,
        }
        .validate()
        .map_err(InvalidOptions::Groups)?;
        Ok(WorkerOptions {
            identities,
            stores,
            groups,
            client: self.group_client,
            driver,
        })
    }
}
