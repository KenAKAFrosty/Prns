use crate::error::{detail, identity_error};
use crate::identity_core::{ApiError, RuntimeFailure, SubmissionFailure};
use crate::{
    group, identity_runtime, ServiceAnnouncePolicy, ServiceCarrierOptions, ServiceLocalStatus,
    ServiceNetworkFailure, ServiceNetworkStart, ServiceNetworkStatus, ServiceNetworking,
    ServiceOpenFailure, ServiceOpenMode, ServiceOption, ServiceRuntime, ServiceRuntimeError,
    ServiceRuntimeOptions, ServiceRuntimeStatus, ServiceStartupRecovery, MAX_DETAIL_BYTES,
};
use prns_service_runtime as runtime;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
#[error("{text}")]
struct Chain {
    text: String,
    #[source]
    cause: Option<Box<Chain>>,
}

#[test]
fn detail_joins_causes_and_cuts_at_a_character_boundary() {
    let short = Chain {
        text: "outer".to_owned(),
        cause: Some(Box::new(Chain {
            text: "inner".to_owned(),
            cause: None,
        })),
    };
    assert_eq!(detail(&short), "outer: inner");

    // Each "é" is two bytes, so the limit falls inside one when the text
    // starts one byte in.
    let long = Chain {
        text: format!("x{}", "é".repeat(MAX_DETAIL_BYTES)),
        cause: None,
    };
    let cut = detail(&long);
    assert_eq!(cut.len(), MAX_DETAIL_BYTES - 1);
    assert_eq!(cut, format!("x{}", "é".repeat(MAX_DETAIL_BYTES / 2 - 1)));
}

#[test]
fn identity_methods_name_each_unavailable_state() {
    let open = Arc::new(runtime::OpenError::CatalogPanicked);
    let cleanup = Arc::new(runtime::CleanupFailure::CatalogPanicked);
    let storage = ApiError::Runtime {
        reason: RuntimeFailure::StorageNotReady,
    };
    assert_eq!(identity_error(runtime::LocalUnavailable::Opening), storage);
    assert_eq!(
        identity_error(runtime::LocalUnavailable::Failed(open)),
        storage
    );
    assert_eq!(
        identity_error(runtime::LocalUnavailable::Closing),
        ApiError::Closing
    );
    assert_eq!(
        identity_error(runtime::LocalUnavailable::Unresolved(cleanup)),
        ApiError::Closing
    );
    assert_eq!(
        identity_error(runtime::LocalUnavailable::Closed),
        ApiError::Submission {
            reason: SubmissionFailure::Closed
        }
    );
}

#[test]
fn a_failed_open_reports_its_cause() {
    let error = runtime::LocalUnavailable::Failed(Arc::new(runtime::OpenError::Suspend(
        runtime::NetworkError::WorkerBusy,
    )));
    assert_eq!(
        ServiceRuntimeError::from(error),
        ServiceRuntimeError::OpenFailed {
            cause: ServiceOpenFailure::Suspend {
                cause: ServiceNetworkFailure::WorkerBusy
            }
        }
    );
}

fn options() -> ServiceRuntimeOptions {
    ServiceRuntimeOptions {
        startup_recovery: ServiceStartupRecovery::Dormant,
        queue_capacity: 32,
        identity_budget: identity_runtime::Budget {
            capacity: identity_runtime::Resources {
                held_keys: 4,
                destinations: 8,
                request_handlers: 8,
                links: 32,
                queue_slots: 256,
            },
            infrastructure_reserve: identity_runtime::Resources::ZERO,
        },
        cache_bytes_per_identity: 1 << 20,
        total_cache_bytes: 4 << 20,
        group_client: group::ClientLimits::default(),
        validation_cache_entries: 4,
        retention: group::retained::Limits {
            max_operations: 32,
            max_bytes: 2 << 20,
            ..Default::default()
        },
        catalog: group::enrollment::CatalogLimits::default(),
        #[cfg(feature = "archive")]
        archive: crate::ServiceGroupArchive::Off,
        carrier: ServiceCarrierOptions {
            operations: 16,
            outgoing_links: 8,
            sync_frame_bytes: 131_072,
            sync_page_items: 8,
            sync_peers: 4,
            sync_inbound_jobs: 16,
            sync_timeout_millis: 5_000,
            enrollment_frame_bytes: 131_072,
            enrollment_inbound_jobs: 4,
            enrollment_timeout_millis: 5_000,
        },
        sync_policy: group::SyncPolicy::default(),
        announce: ServiceAnnouncePolicy::ManualOnly,
        #[cfg(feature = "connections")]
        connections: crate::ServiceSavedConnections::Off,
    }
}

#[test]
fn a_zero_count_is_refused_by_name_before_the_filesystem() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("runtime");
    let mut invalid = options();
    invalid.queue_capacity = 0;
    let opened = ServiceRuntime::open(
        path.to_string_lossy().into_owned(),
        ServiceOpenMode::CreateNew,
        ServiceNetworking::Offline,
        invalid,
    );
    assert_eq!(
        opened.err(),
        Some(ServiceRuntimeError::OpenFailed {
            cause: ServiceOpenFailure::InvalidOptions {
                option: ServiceOption::Identities,
                detail: "queue_capacity is zero".to_owned(),
            }
        })
    );
    assert!(!path.exists());
}

fn network_start() -> Arc<ServiceNetworkStart> {
    Arc::new(ServiceNetworkStart::from_start(runtime::NetworkStart {
        host: runtime::HostConfig {
            identity: prns_host::IdentityConfig::GenerateEphemeral,
            persistence: prns_host::PersistenceConfig::Ephemeral,
            role: prns_host::HostRole::Endpoint,
            destinations: vec![],
            required_capabilities: vec![],
            limits: prns_host::PrnsLimits::balanced(),
        },
        embedding: runtime::HostEmbedding::default(),
    }))
}

#[test]
fn a_network_start_is_used_once_even_when_refused() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("runtime");
    let start = network_start();
    let mut invalid = options();
    invalid.total_cache_bytes = 0;
    assert!(matches!(
        ServiceRuntime::open(
            path.to_string_lossy().into_owned(),
            ServiceOpenMode::CreateNew,
            ServiceNetworking::Start {
                start: start.clone()
            },
            invalid,
        ),
        Err(ServiceRuntimeError::OpenFailed {
            cause: ServiceOpenFailure::InvalidOptions {
                option: ServiceOption::Caches,
                ..
            }
        })
    ));
    assert!(!path.exists());
    let runtime = ServiceRuntime::open(
        path.to_string_lossy().into_owned(),
        ServiceOpenMode::CreateNew,
        ServiceNetworking::Offline,
        options(),
    )
    .unwrap();
    assert_eq!(
        runtime.start_networking(start).err(),
        Some(ServiceRuntimeError::NetworkStartUsed)
    );
    let executor = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    executor.block_on(runtime.shutdown().wait()).unwrap();
}

#[test]
fn an_offline_runtime_starts_and_stops_a_host() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("runtime");
    let runtime = ServiceRuntime::open(
        path.to_string_lossy().into_owned(),
        ServiceOpenMode::CreateNew,
        ServiceNetworking::Offline,
        options(),
    )
    .unwrap();
    let executor = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    executor.block_on(runtime.ready()).unwrap();
    assert_eq!(
        runtime.status(),
        ServiceRuntimeStatus {
            local: ServiceLocalStatus::Ready,
            network: ServiceNetworkStatus::Offline,
            announcement_failure: None,
            latest_identity_diagnostic: None,
        }
    );
    let change = runtime.start_networking(network_start()).unwrap();
    assert_eq!(change.generation(), 1);
    executor.block_on(change.wait()).unwrap();
    assert_eq!(executor.block_on(runtime.network_ready()), Ok(1));
    executor
        .block_on(runtime.stop_networking().unwrap().wait())
        .unwrap();
    assert_eq!(
        executor.block_on(runtime.network_ready()),
        Err(ServiceRuntimeError::Offline)
    );
    executor.block_on(runtime.shutdown().wait()).unwrap();
    assert_eq!(runtime.status().local, ServiceLocalStatus::Closed);
    assert_eq!(
        runtime.identities().err(),
        Some(ServiceRuntimeError::Closed)
    );
}
