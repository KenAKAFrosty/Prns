#![allow(clippy::unwrap_used, clippy::panic)]
use super::{releases_files, Claim, Registry};
use prns_host_runtime::HostEmbedding;
use prns_service_runtime_uniffi::{
    ServiceCleanupFailure, ServiceCleanupRetry, ServiceLocalStatus, ServiceOpenFailure,
};

#[test]
fn only_a_closed_or_failed_runtime_releases_the_files() {
    let cases = [
        (ServiceLocalStatus::Opening, false),
        (ServiceLocalStatus::Ready, false),
        (ServiceLocalStatus::Closing, false),
        (ServiceLocalStatus::Closed, true),
        (
            ServiceLocalStatus::Failed {
                cause: ServiceOpenFailure::CatalogPanicked,
            },
            true,
        ),
        (
            ServiceLocalStatus::Unresolved {
                cause: ServiceCleanupFailure::CatalogPanicked,
                retry: ServiceCleanupRetry::Available,
            },
            false,
        ),
    ];
    for (local, released) in cases {
        assert_eq!(releases_files(&local), released, "{local:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_lookup_during_a_new_start_never_returns_the_closed_runtime() {
    use super::installation::block_on;
    use prns_storage::files;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    };

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "prns-app-replacement-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    files::create_private_directory(&path).unwrap();
    let registry = Arc::new(Registry::with_initial_connections(|| Ok(vec![])));
    let old = registry.prepare_new(&path).unwrap();
    block_on(old.ready()).unwrap();
    block_on(registry.shutdown().unwrap().wait()).unwrap();
    assert_eq!(old.status().local, ServiceLocalStatus::Closed);

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let thread = {
        let registry = Arc::clone(&registry);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        std::thread::spawn(move || {
            // Hold the claim a start holds, without depending on file timing.
            registry.lock().claimed = true;
            let claim = Claim {
                registry: &registry,
            };
            entered.wait();
            release.wait();
            drop(claim);
        })
    };
    entered.wait();
    let lookup = registry.owner();
    let close = registry.shutdown();
    release.wait();
    thread.join().unwrap();
    assert!(matches!(
        lookup,
        Err(super::AppBootstrapError::StartInProgress)
    ));
    assert!(matches!(
        close,
        Err(super::AppBootstrapError::StartInProgress)
    ));

    let reopened = registry
        .open_existing(&path, HostEmbedding::default())
        .unwrap();
    assert!(!Arc::ptr_eq(&old, &reopened));
    block_on(reopened.ready()).unwrap();
    block_on(registry.shutdown().unwrap().wait()).unwrap();
    assert_eq!(reopened.status().local, ServiceLocalStatus::Closed);
    drop((reopened, old, registry));
    std::fs::remove_dir_all(path).unwrap();
}
