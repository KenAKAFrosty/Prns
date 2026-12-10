//! Options and identity steps shared by the tests. They go through the
//! public runtime API only.
pub mod journey;
#[cfg(all(feature = "contact-card", feature = "archive"))]
pub mod wire;

use prns_groups as groups;
use prns_groups_reticulum as transport;
use prns_identities::api::{
    Command, CreateKey, CreateRequestId, IdentityCatalogClient, IdentityClient, Snapshot,
};
use prns_identities_core as core;
pub use prns_service_runtime::GROUP_SERVICE;
use prns_service_runtime::{
    AnnouncePolicy, CarrierOptions, HostEmbedding, NetworkStart, RuntimeOptions, StartupRecovery,
};
use std::{num::NonZeroUsize, time::Duration};

/// How long one step may take before the test fails.
pub const WAIT: Duration = Duration::from_secs(10);
pub const QUERY_PAGE: groups::PageLimits = groups::PageLimits {
    max_rows: 64,
    max_bytes: 64 * 1024,
};

/// Like `assert!(matches!(..))`, but shows the value that did not match.
macro_rules! assert_matches {
    ($value:expr, $pattern:pat $(if $guard:expr)? $(,)?) => {
        match $value {
            $pattern $(if $guard)? => {}
            ref other => panic!("{other:?} does not match {}", stringify!($pattern $(if $guard)?)),
        }
    };
}
pub(crate) use assert_matches;

pub fn carrier() -> CarrierOptions {
    CarrierOptions {
        operations: 16,
        outgoing_links: 8,
        sync: transport::Limits {
            max_frame_bytes: 131_072,
            max_page_items: 8,
            max_peers: 4,
            inbound_jobs: 16,
            exchange_timeout: Duration::from_secs(5),
        },
        enrollment: transport::enrollment::Limits {
            max_frame_bytes: 131_072,
            inbound_jobs: 4,
            exchange_timeout: Duration::from_secs(5),
        },
    }
}

pub fn options() -> RuntimeOptions {
    RuntimeOptions {
        startup_recovery: StartupRecovery::Dormant,
        queue_capacity: NonZeroUsize::new(32).unwrap(),
        identity_budget: prns_identities_runtime::Budget {
            capacity: prns_identities_runtime::Resources {
                held_keys: 4,
                destinations: 8,
                request_handlers: 8,
                links: 32,
                queue_slots: 256,
            },
            infrastructure_reserve: prns_identities_runtime::Resources::ZERO,
        },
        cache_bytes_per_identity: 1 << 20,
        total_cache_bytes: 4 << 20,
        group_client: groups::ClientLimits::default(),
        validation_cache_entries: NonZeroUsize::new(4).unwrap(),
        retention: groups::retained::Limits {
            max_operations: 32,
            max_bytes: 2 << 20,
            ..Default::default()
        },
        catalog: groups::enrollment::CatalogLimits::default(),
        #[cfg(feature = "archive")]
        archive: prns_service_runtime::GroupArchive::Off,
        carrier: carrier(),
        sync_policy: groups::SyncPolicy::default(),
        announce: AnnouncePolicy::ManualOnly,
        #[cfg(feature = "connections")]
        connections: prns_service_runtime::SavedConnections::Off,
    }
}

pub fn host() -> prns_host::HostConfig {
    prns_host::HostConfig {
        identity: prns_host::IdentityConfig::GenerateEphemeral,
        persistence: prns_host::PersistenceConfig::Ephemeral,
        role: prns_host::HostRole::Endpoint,
        destinations: vec![],
        required_capabilities: vec![],
        limits: prns_host::PrnsLimits::balanced(),
    }
}

pub fn start(embedding: HostEmbedding) -> NetworkStart {
    NetworkStart {
        host: host(),
        embedding,
    }
}

/// Create an identity with a generated key. `nonce` makes the request unique.
pub async fn create(
    catalog: &IdentityCatalogClient,
    nonce: u8,
    name: Option<&str>,
) -> IdentityClient {
    let scope = catalog.creation_scope().await.unwrap();
    let created = catalog
        .create_or_recover(
            CreateRequestId {
                scope,
                nonce: [nonce; 32],
            },
            CreateKey::Generate,
            core::Metadata::new("test identity", name).unwrap(),
            vec![],
        )
        .await
        .unwrap();
    let core::OperationResult::Created { identity } = created.result else {
        panic!("not created: {:?}", created.result);
    };
    let record = catalog
        .identities()
        .await
        .unwrap()
        .into_iter()
        .find(|record| record.id == identity)
        .unwrap();
    catalog.identity(record.reference()).unwrap()
}

/// Run one transition to its result. The catalog has no completion
/// notification, so this polls with a deadline.
pub async fn transition(
    catalog: &IdentityCatalogClient,
    identity: &IdentityClient,
    target: core::TransitionTarget,
) -> core::OperationResult {
    tokio::time::timeout(WAIT, async {
        let prepared = identity.prepare(target).await.unwrap();
        let token = catalog
            .reserve(prepared.clone(), core::CommandDigest([7; 32]))
            .await
            .unwrap();
        identity.begin(token, prepared.clone()).await.unwrap();
        loop {
            let state = catalog
                .operation(token, Command::Transition(prepared.clone()))
                .await
                .unwrap();
            if let core::OperationState::Completed(result) = state {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the transition did not complete")
}

/// Add the group service to a new identity.
pub async fn configured(
    catalog: &IdentityCatalogClient,
    nonce: u8,
    name: Option<&str>,
) -> IdentityClient {
    let identity = create(catalog, nonce, name).await;
    let added = transition(
        catalog,
        &identity,
        core::TransitionTarget::AddService(GROUP_SERVICE),
    )
    .await;
    assert!(
        matches!(
            added,
            core::OperationResult::ServiceAdded {
                service: GROUP_SERVICE,
                ..
            }
        ),
        "{added:?}"
    );
    identity
}

/// Wait until the identity's snapshot satisfies `settled`. Snapshots have no
/// change notification, so this polls with a deadline.
pub async fn settle(identity: &IdentityClient, settled: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let polled = tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = identity.snapshot().await.unwrap();
            if settled(&snapshot) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    match polled {
        Ok(snapshot) => snapshot,
        Err(_) => panic!(
            "the identity did not settle: {:?}",
            identity.snapshot().await
        ),
    }
}

/// Wait until the identity runs on the current host.
pub async fn running(identity: &IdentityClient) -> Snapshot {
    settle(identity, |snapshot| {
        snapshot.runtime == core::RuntimeStatus::Running && snapshot.identity.pending.is_none()
    })
    .await
}
