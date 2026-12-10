//! Deleting the installation on request.
use crate::support::{local, no_profiles, wait, Root};
use prns_chat_app::bootstrap::{AppBootstrapError, Registry};
use prns_host_runtime::HostEmbedding;
use prns_service_runtime_uniffi::ServiceLocalStatus;
use prns_storage::files;
use std::{
    future::Future,
    sync::Arc,
    task::{Context, Waker},
    time::Duration,
};

#[test]
fn a_reset_closes_everything_and_keeps_the_platform_files() {
    let root = Root::new();
    std::fs::write(root.0.join("platform-preferences"), b"keep").unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry
        .start_new(&root.0, HostEmbedding::default())
        .unwrap();
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    let catalog = owner.identities().unwrap();
    let profiles = registry.connection_profiles().unwrap();
    let operations = registry.remote_control_operations().unwrap();
    let review = registry.prepare_reset().unwrap();
    assert!(!review.deletion_started());
    assert!(root.marker().exists());
    wait(registry.reset(Arc::clone(&review))).unwrap();
    assert!(review.deletion_started());
    assert_eq!(local(&owner), ServiceLocalStatus::Closed);
    assert!(matches!(
        registry.owner(),
        Err(AppBootstrapError::NotStarted)
    ));
    assert!(wait(catalog.identities()).is_err());
    assert!(wait(profiles.snapshot()).is_err());
    assert!(!root.installation().exists());
    assert_eq!(
        std::fs::read(root.0.join("platform-preferences")).unwrap(),
        b"keep"
    );
    // A finished reset can be repeated with the same review.
    wait(registry.reset(Arc::clone(&review))).unwrap();
    let new_operations = registry.remote_control_operations().unwrap();
    assert!(!Arc::ptr_eq(&operations, &new_operations));
    let fresh = registry
        .start_new(&root.0, HostEmbedding::default())
        .unwrap();
    wait(fresh.ready()).unwrap();
    assert!(matches!(
        wait(registry.reset(review)),
        Err(AppBootstrapError::StaleResetReview)
    ));
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_reset_removes_a_damaged_installation_that_never_opened() {
    let root = Root::new();
    files::create_private_directory(&root.installation()).unwrap();
    std::fs::write(root.installation().join("partial"), b"damaged").unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    assert!(matches!(
        registry.prepare_reset(),
        Err(AppBootstrapError::NotStarted)
    ));
    assert!(matches!(
        registry.open_existing(&root.0, HostEmbedding::default()),
        Err(AppBootstrapError::MissingMarker)
    ));
    assert!(matches!(
        registry.owner(),
        Err(AppBootstrapError::NotStarted)
    ));
    let review = registry.prepare_reset().unwrap();
    wait(registry.reset(review)).unwrap();
    assert!(!root.installation().exists());
    let fresh = registry
        .start_new(&root.0, HostEmbedding::default())
        .unwrap();
    wait(fresh.ready()).unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_reset_refuses_a_replaced_directory_or_marker_and_deletes_nothing() {
    let root = Root::new();
    files::create_private_directory(&root.installation()).unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    assert!(registry
        .open_existing(&root.0, HostEmbedding::default())
        .is_err());
    let review = registry.prepare_reset().unwrap();
    std::fs::rename(root.installation(), root.0.join("previous")).unwrap();
    files::create_private_directory(&root.installation()).unwrap();
    std::fs::write(root.installation().join("keep"), b"different").unwrap();
    assert!(matches!(
        wait(registry.reset(Arc::clone(&review))),
        Err(AppBootstrapError::StaleResetReview)
    ));
    assert!(!review.deletion_started());
    assert!(root.installation().join("keep").exists());
    let review = registry.prepare_reset().unwrap();
    std::fs::write(root.marker(), b"changed").unwrap();
    assert!(matches!(
        wait(registry.reset(review)),
        Err(AppBootstrapError::StaleResetReview)
    ));
    assert!(root.installation().join("keep").exists());
}

#[test]
fn a_failed_deletion_keeps_the_marker_and_the_same_review_finishes_it() {
    use std::os::unix::fs::PermissionsExt;
    let root = Root::new();
    files::create_private_directory(&root.installation()).unwrap();
    let child = root.installation().join("blocked");
    files::create_private_directory(&child).unwrap();
    std::fs::write(child.join("data"), b"kept until the retry").unwrap();
    std::fs::write(root.marker(), b"damaged marker").unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    assert!(registry
        .open_existing(&root.0, HostEmbedding::default())
        .is_err());
    let review = registry.prepare_reset().unwrap();
    std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed = wait(registry.reset(Arc::clone(&review)));
    std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(failed.is_err());
    assert!(review.deletion_started());
    assert!(root.marker().exists());
    wait(registry.reset(review)).unwrap();
    assert!(!root.installation().exists());
}

#[test]
fn a_dropped_reset_keeps_the_files_and_holds_off_other_starts_until_it_ends() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let embedding = HostEmbedding {
        prepare_interfaces: Some(Box::new(move |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(vec![])
        })),
        ..HostEmbedding::default()
    };
    let owner = registry.start_new(&root.0, embedding).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let review = registry.prepare_reset().unwrap();
    let mut reset = Box::pin(registry.reset(Arc::clone(&review)));
    assert!(reset
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    assert!(root.marker().exists());
    assert!(matches!(
        registry.open_existing(&root.0, HostEmbedding::default()),
        Err(AppBootstrapError::StartInProgress)
    ));
    drop(reset);
    assert!(root.marker().exists());
    assert!(!review.deletion_started());
    release_tx.send(()).unwrap();
    wait(registry.reset(review)).unwrap();
    assert_eq!(local(&owner), ServiceLocalStatus::Closed);
    assert!(!root.installation().exists());
}

#[test]
fn a_review_of_a_damaged_installation_is_stale_after_another_start() {
    let root = Root::new();
    files::create_private_directory(&root.installation()).unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    assert!(registry
        .open_existing(&root.0, HostEmbedding::default())
        .is_err());
    let review = registry.prepare_reset().unwrap();
    assert!(registry.prepare_existing(&root.0).is_err());
    assert!(matches!(
        wait(registry.reset(review)),
        Err(AppBootstrapError::StaleResetReview)
    ));
    wait(registry.reset(registry.prepare_reset().unwrap())).unwrap();
}

#[test]
fn the_platform_can_name_its_root_for_a_reset_without_opening_the_installation() {
    let root = Root::new();
    files::create_private_directory(&root.installation()).unwrap();
    std::fs::write(root.marker(), b"damaged marker").unwrap();
    std::fs::write(root.0.join("keep"), b"platform preferences").unwrap();
    let registry = Registry::with_initial_connections(|| panic!("a capture made profiles"));
    registry.capture_reset_root(&root.0).unwrap();
    assert!(matches!(
        registry.owner(),
        Err(AppBootstrapError::NotStarted)
    ));
    let other = Root::new();
    files::create_private_directory(&other.installation()).unwrap();
    assert!(matches!(
        registry.capture_reset_root(&other.0),
        Err(AppBootstrapError::DifferentInstallation)
    ));
    let review = registry.prepare_reset().unwrap();
    wait(registry.reset(review)).unwrap();
    assert!(!root.installation().exists());
    assert!(root.0.join("keep").exists());
}
