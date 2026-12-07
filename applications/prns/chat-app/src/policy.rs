//! The limits and defaults PRNS Chat opens its installation with. They bound
//! queues, caches and storage; they say nothing about radio speed.
use prns_core::remote_control::RemoteControlStorageRequirements;
use prns_groups_reticulum as transport;
use prns_host::{Bitrate, InterfaceConfig};
use prns_host_runtime::connections::{self, tcp_client_config, Profile, ProfileId};
use prns_service_runtime_uniffi::{
    group::{archive, enrollment::CatalogLimits, retained, ClientLimits, GroupProfile, SyncPolicy},
    group_core::ApiError,
    group_store_redb::RedbLimits,
    identity_runtime::{Budget, Resources},
    runtime::{
        AnnouncePolicy, CarrierOptions, GroupArchive, RuntimeOptions, SavedConnections,
        StartupRecovery, MAX_IDENTITIES,
    },
};
use std::{num::NonZeroUsize, sync::Arc, time::Duration};

/// The TCP relay a new installation connects to. It is a `prnsd` node on
/// Fly.io that the app's author runs for alpha testers; nothing else depends
/// on it, and a tester can disable or delete the profile.
pub const TEST_RELAY_HOST: &str = "prns.fly.dev";
pub const TEST_RELAY_PORT: u16 = 4242;
pub const TEST_RELAY_LABEL: &str = "PRNS Chat test relay";
const LOCAL_NETWORK_LABEL: &str = "Local network";

/// Remote Control operations whose results this process keeps.
pub(crate) const REMOTE_CONTROL_OPERATIONS: u32 = 16;
const KIB: u32 = 1024;
const MIB: u32 = 1024 * KIB;

/// The largest enrollment frame the app accepts, for invitations and joins.
const ENROLLMENT_FRAME_BYTES: u32 = 512 * KIB;
const SYNC_FRAME_BYTES: usize = 128 * KIB as usize;
const SYNC_PAGE_ITEMS: usize = 64;
const SYNC_PEERS: usize = 8;
const INBOUND_JOBS: usize = 8;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Host operations and outgoing links one identity's group carrier may hold.
const CARRIER_OPERATIONS: usize = 16;
const CARRIER_OUTGOING_LINKS: usize = 8;

/// Identity commands that can wait in the storage worker's queue.
const QUEUE_CAPACITY: u32 = 64;
const QUEUE: NonZeroUsize = NonZeroUsize::new(QUEUE_CAPACITY as usize).expect("64 is not zero");
/// Destinations and request handlers each identity may register.
const DESTINATIONS_PER_IDENTITY: u32 = 2;
const REQUEST_HANDLERS_PER_IDENTITY: u32 = 2;
/// Bounded Remote Control exchanges, plus one outgoing and one incoming pairing.
const MANAGEMENT_LINKS: u32 = REMOTE_CONTROL_OPERATIONS + 2;
const IDENTITY_CACHE_BYTES: usize = 8 * MIB as usize;
const VALIDATION_CACHE_ENTRIES: NonZeroUsize = NonZeroUsize::new(1024).expect("1024 is not zero");
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The saved-connection store: at most one profile per editable row plus the
/// two defaults, and its worker queue and cache.
const CONNECTION_PROFILES: u32 = 17;
const CONNECTION_STORE_BYTES: u32 = 32 * KIB;
const CONNECTION_QUEUE: NonZeroUsize = NonZeroUsize::new(16).expect("16 is not zero");
const CONNECTION_CACHE_BYTES: usize = MIB as usize;

/// A count the core reports as `usize` that the identity budget holds as
/// `u32`. The conversion is checked when the crate compiles.
const fn budget_count(count: usize) -> u32 {
    assert!(count <= u32::MAX as usize, "a budget count exceeds u32");
    count as u32
}
const MANAGEMENT: RemoteControlStorageRequirements = RemoteControlStorageRequirements::AVAILABLE;
const MANAGEMENT_KEYS: u32 = budget_count(MANAGEMENT.held_identities());
const MANAGEMENT_DESTINATIONS: u32 = budget_count(MANAGEMENT.upstream_app_destinations());
const MANAGEMENT_REQUEST_HANDLERS: u32 = budget_count(MANAGEMENT.request_handlers());
const IDENTITIES: u32 = budget_count(MAX_IDENTITIES);
const CARRIER_LINKS: u32 = budget_count(CARRIER_OUTGOING_LINKS);
/// One identity's queue slots: its carrier operations and inbound jobs, and
/// one for the identity itself.
const QUEUES_PER_IDENTITY: u32 = budget_count(CARRIER_OPERATIONS + 2 * INBOUND_JOBS + 1);

/// The group profile a new group is created with. `max_members` comes from
/// the person creating the group; the other limits are the library defaults
/// for text messages.
#[uniffi::export]
pub fn application_group_profile(max_members: u32) -> Result<GroupProfile, ApiError> {
    let defaults = GroupProfile::DEFAULT;
    let profile = prns_service_runtime_uniffi::group::resolve_group_profile(
        max_members,
        defaults.max_record_body_bytes,
        defaults.max_wire_bytes,
        defaults.max_snapshot_bytes,
    )?;
    if profile.max_enrollment_frame_bytes > ENROLLMENT_FRAME_BYTES {
        return Err(ApiError::InvalidInput);
    }
    Ok(profile)
}

/// The connection profiles a new installation starts with: LAN discovery,
/// off, and the test relay, on. Opening an existing installation never adds
/// them back.
pub fn initial_connection_profiles() -> Result<Vec<Profile>, connections::Error> {
    Ok(vec![
        Profile {
            id: ProfileId::generate()?,
            label: LOCAL_NETWORK_LABEL.into(),
            enabled: false,
            config: InterfaceConfig::AutoLan {
                group_id: None,
                discovery_scope: None,
                discovery_port: None,
                data_port: None,
                devices: vec![],
                ignored_devices: vec![],
                multicast_address_type: None,
            },
            routing: None,
        },
        Profile {
            id: ProfileId::generate()?,
            label: TEST_RELAY_LABEL.into(),
            enabled: true,
            config: tcp_client_config(TEST_RELAY_HOST, TEST_RELAY_PORT, Bitrate::Auto)?,
            routing: None,
        },
    ])
}

pub fn connection_options() -> connections::Options {
    connections::Options {
        limits: connections::Limits {
            profiles: CONNECTION_PROFILES,
            encoded_bytes: CONNECTION_STORE_BYTES,
        },
        queue_capacity: CONNECTION_QUEUE,
        cache_bytes: CONNECTION_CACHE_BYTES,
    }
}

/// The runtime options of the installation. New groups keep their history
/// until it is deleted; a full budget is a visible error. Startup resumes
/// every identity that was enabled or had unfinished work.
pub fn application_options(connections: SavedConnections) -> RuntimeOptions {
    let carrier = CarrierOptions {
        operations: CARRIER_OPERATIONS,
        outgoing_links: CARRIER_OUTGOING_LINKS,
        sync: transport::Limits {
            max_frame_bytes: SYNC_FRAME_BYTES,
            max_page_items: SYNC_PAGE_ITEMS,
            max_peers: SYNC_PEERS,
            inbound_jobs: INBOUND_JOBS,
            exchange_timeout: EXCHANGE_TIMEOUT,
        },
        enrollment: transport::enrollment::Limits {
            max_frame_bytes: ENROLLMENT_FRAME_BYTES as usize,
            inbound_jobs: INBOUND_JOBS,
            exchange_timeout: EXCHANGE_TIMEOUT,
        },
    };
    // Remote Control runs beside the identities on the same host, so its
    // keys, destinations, handlers, links and queue slots are reserved first.
    let management = Resources {
        held_keys: MANAGEMENT_KEYS,
        destinations: MANAGEMENT_DESTINATIONS,
        request_handlers: MANAGEMENT_REQUEST_HANDLERS,
        links: MANAGEMENT_LINKS,
        queue_slots: QUEUE_CAPACITY + REMOTE_CONTROL_OPERATIONS,
    };
    RuntimeOptions {
        startup_recovery: StartupRecovery::RecoverCurrent,
        queue_capacity: QUEUE,
        identity_budget: Budget {
            capacity: Resources {
                held_keys: IDENTITIES + management.held_keys,
                destinations: IDENTITIES * DESTINATIONS_PER_IDENTITY + management.destinations,
                request_handlers: IDENTITIES * REQUEST_HANDLERS_PER_IDENTITY
                    + management.request_handlers,
                links: IDENTITIES * CARRIER_LINKS + management.links,
                queue_slots: IDENTITIES * QUEUES_PER_IDENTITY + management.queue_slots,
            },
            infrastructure_reserve: management,
        },
        cache_bytes_per_identity: IDENTITY_CACHE_BYTES,
        total_cache_bytes: MAX_IDENTITIES * IDENTITY_CACHE_BYTES,
        group_client: ClientLimits {
            max_job_bytes: u64::from(MIB),
            max_pending_job_bytes: 8 * u64::from(MIB),
        },
        validation_cache_entries: VALIDATION_CACHE_ENTRIES,
        retention: retained::Limits {
            max_operations: 256,
            max_bytes: 8 * u64::from(MIB),
            ..retained::Limits::default()
        },
        catalog: CatalogLimits {
            // No count quota: the byte, row and storage limits below apply.
            max_groups: None,
            max_catalog_bytes: 256 * u64::from(MIB),
            max_enrollment_frame_bytes: ENROLLMENT_FRAME_BYTES,
            max_row_bytes: MIB,
            max_transaction_rows: 512,
            max_transaction_bytes: 8 * u64::from(MIB),
            max_maintenance_rows: 32,
            max_incoming_invitations: 4,
            max_incoming_per_peer: 2,
            namespace: RedbLimits {
                max_changes: 512,
                max_key_bytes: 256,
                max_value_bytes: 2 * u64::from(MIB),
                max_staged_bytes: 8 * u64::from(MIB),
                max_live_objects: 65_536,
                max_live_bytes: 256 * u64::from(MIB),
                max_receipts: 16_384,
            },
        },
        archive: GroupArchive::Keep(archive::Limits {
            max_records: 100_000,
            max_bytes: 256 * u64::from(MIB),
        }),
        carrier,
        sync_policy: SyncPolicy::default(),
        announce: AnnouncePolicy::Every(ANNOUNCE_INTERVAL),
        connections,
    }
}

/// The options with no saved connections, for the identity catalog a new
/// installation creates before any connection store is bound.
pub(crate) fn offline_options() -> RuntimeOptions {
    application_options(SavedConnections::Off)
}

/// Saved connections bound to every host the installation starts.
pub(crate) fn bound_options(profiles: &Arc<connections::ProfileOwner>) -> RuntimeOptions {
    application_options(SavedConnections::Bind(Arc::clone(profiles)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_group_profile_fits_the_catalog_and_carrier() -> Result<(), ApiError> {
        let profile = application_group_profile(256)?;
        let options = offline_options();
        assert_eq!(options.catalog.max_groups, None);
        assert!(profile.validate().is_ok());
        assert!(options.catalog.validate().is_ok());
        assert!(
            profile.max_enrollment_frame_bytes as usize
                <= options.carrier.enrollment.max_frame_bytes
        );
        assert!(profile.max_enrollment_frame_bytes <= options.catalog.max_enrollment_frame_bytes);
        assert!(application_group_profile(0).is_err());
        assert!(application_group_profile(u32::MAX).is_err());
        Ok(())
    }

    #[test]
    fn a_new_installation_offers_lan_off_and_the_test_relay_on() -> Result<(), connections::Error> {
        let profiles = initial_connection_profiles()?;
        let summary: Vec<_> = profiles
            .iter()
            .map(|profile| (profile.label.as_str(), profile.enabled))
            .collect();
        assert_eq!(
            summary,
            [(LOCAL_NETWORK_LABEL, false), (TEST_RELAY_LABEL, true)]
        );
        assert_eq!(
            profiles[1].config,
            tcp_client_config(TEST_RELAY_HOST, TEST_RELAY_PORT, Bitrate::Auto)?
        );
        Ok(())
    }
}
