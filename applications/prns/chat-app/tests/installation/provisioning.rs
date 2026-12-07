//! Importing the phone's identity as the controller of a new installation.
use crate::support::{local, no_profiles, wait, Root};
use prns_chat_app::bootstrap::{
    app_review_phone_identity_file, AppBootstrapError, PhoneIdentityImportError, Registry,
};
use prns_core::identity::{IdentityHash, PrivateIdentityMaterial};
use prns_host_runtime::HostEmbedding;
use prns_service_runtime_uniffi::{identity::keys::KeyOwner, ServiceLocalStatus};
use prns_storage::files;
use std::sync::Arc;

fn hash_of(secret: [u8; 64]) -> IdentityHash {
    PrivateIdentityMaterial::from_bytes(secret).identity_hash()
}

#[test]
fn a_review_accepts_only_a_regular_64_byte_file() {
    let root = Root::new();
    let path = root.0.join("selected.key");
    for size in [0, 63, 65, 4096] {
        std::fs::write(&path, vec![7; size]).unwrap();
        assert!(matches!(
            app_review_phone_identity_file(path.to_str().unwrap().to_owned()),
            Err(PhoneIdentityImportError::InvalidKeyFile)
        ));
    }
    assert!(matches!(
        app_review_phone_identity_file("selected.key".to_owned()),
        Err(PhoneIdentityImportError::InvalidPath)
    ));
    let link = root.0.join("link.key");
    std::fs::write(&path, [7; 64]).unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(matches!(
        app_review_phone_identity_file(link.to_str().unwrap().to_owned()),
        Err(PhoneIdentityImportError::InvalidPath)
    ));
    assert!(matches!(
        app_review_phone_identity_file(root.0.to_str().unwrap().to_owned()),
        Err(PhoneIdentityImportError::InvalidPath)
    ));
    let reviewed = root.review(&[7; 64]);
    assert_eq!(reviewed.identity_hash(), hash_of([7; 64]).as_bytes());
}

#[test]
fn an_imported_controller_ignores_later_file_changes_and_survives_a_reopen() {
    let root = Root::new();
    let reviewed = root.review(&[42; 64]);
    let expected = hash_of([42; 64]);
    std::fs::write(root.0.join("selected.key"), [43; 64]).unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    let owner = registry
        .start_imported(&root.0, &reviewed, HostEmbedding::default())
        .unwrap();
    wait(owner.ready()).unwrap();
    wait(owner.network_ready()).unwrap();
    let target = root.target_hash();
    assert_eq!(root.controller_hash(), expected);
    assert_ne!(target, expected);
    assert_eq!(
        owner.host().unwrap().identity_hash().unwrap().as_slice(),
        expected.as_bytes()
    );
    assert!(wait(owner.identities().unwrap().identities())
        .unwrap()
        .is_empty());
    // A running installation never turns an import into a plain reopen.
    let other = root.review(&[43; 64]);
    assert!(matches!(
        registry.start_imported(&root.0, &other, HostEmbedding::default()),
        Err(AppBootstrapError::ImportRequiresNewInstallation)
    ));
    wait(registry.shutdown().unwrap().wait()).unwrap();
    let key = KeyOwner::open_existing(root.controller(), expected).unwrap();
    assert_eq!(key.lease().material().as_bytes(), &[42; 64]);
    drop(key);
    let reopened = registry
        .open_existing(&root.0, HostEmbedding::default())
        .unwrap();
    wait(reopened.ready()).unwrap();
    wait(reopened.network_ready()).unwrap();
    assert_eq!(
        reopened.host().unwrap().identity_hash().unwrap().as_slice(),
        expected.as_bytes()
    );
    assert_eq!(root.target_hash(), target);
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn an_import_refuses_an_existing_installation_and_writes_no_key_into_it() {
    let root = Root::new();
    let reviewed = root.review(&[42; 64]);
    files::create_private_directory(&root.installation()).unwrap();
    std::fs::write(root.installation().join("earlier"), b"keep").unwrap();
    let registry = Registry::with_initial_connections(no_profiles);
    assert!(matches!(
        registry.start_imported(&root.0, &reviewed, HostEmbedding::default()),
        Err(AppBootstrapError::ImportRequiresNewInstallation)
    ));
    assert_eq!(
        std::fs::read(root.installation().join("earlier")).unwrap(),
        b"keep"
    );
    assert!(!root.controller().exists());
    assert!(!root.target().exists());
    assert!(matches!(
        registry.owner(),
        Err(AppBootstrapError::NotStarted)
    ));
}

#[test]
fn a_kept_review_can_be_replaced_and_an_old_id_cannot_cancel_the_new_one() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let first = root.review(&[42; 64]);
    let selection = registry
        .retain_phone_identity_import(Arc::clone(&first))
        .unwrap();
    assert_eq!(selection.id.len(), 64);
    assert!(selection
        .id
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
    assert_eq!(
        registry.pending_phone_identity_import(),
        Some(selection.clone())
    );
    assert_eq!(Arc::strong_count(&first), 2);
    let next = registry
        .retain_phone_identity_import(root.review(&[43; 64]))
        .unwrap();
    assert_ne!(next.id, selection.id);
    assert_eq!(Arc::strong_count(&first), 1);
    assert!(matches!(
        registry.cancel_phone_identity_import(&selection.id),
        Err(PhoneIdentityImportError::StaleReview)
    ));
    assert_eq!(registry.pending_phone_identity_import(), Some(next.clone()));
    assert!(matches!(
        registry.prepare_retained_phone_identity_import(&root.0, &selection.id),
        Err(AppBootstrapError::StaleImportReview)
    ));
    assert!(!root.installation().exists());
    registry.cancel_phone_identity_import(&next.id).unwrap();
    assert_eq!(registry.pending_phone_identity_import(), None);
}

#[test]
fn a_kept_review_creates_the_installation_offline_and_is_released_once_ready() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let reviewed = root.review(&[42; 64]);
    let expected = hash_of([42; 64]);
    let selection = registry.retain_phone_identity_import(reviewed).unwrap();
    std::fs::remove_file(root.0.join("selected.key")).unwrap();
    let owner = registry
        .prepare_retained_phone_identity_import(&root.0, &selection.id)
        .unwrap();
    wait(owner.ready()).unwrap();
    assert!(owner.host().is_err());
    assert!(wait(owner.identities().unwrap().identities())
        .unwrap()
        .is_empty());
    assert_eq!(root.controller_hash(), expected);
    assert_eq!(
        registry.pending_phone_identity_import(),
        Some(selection.clone())
    );
    registry
        .cancel_phone_identity_import(&selection.id)
        .unwrap();
    assert_eq!(registry.pending_phone_identity_import(), None);
    assert!(matches!(
        registry.prepare_retained_phone_identity_import(&root.0, &selection.id),
        Err(AppBootstrapError::StaleImportReview)
    ));
    wait(registry.shutdown().unwrap().wait()).unwrap();
    let key = KeyOwner::open_existing(root.controller(), expected).unwrap();
    assert_eq!(key.lease().material().as_bytes(), &[42; 64]);
}

#[test]
fn an_ordinary_create_discards_a_pending_review_without_using_it() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    registry
        .retain_phone_identity_import(root.review(&[42; 64]))
        .unwrap();
    let owner = registry.prepare_new(&root.0).unwrap();
    wait(owner.ready()).unwrap();
    assert_ne!(root.controller_hash(), hash_of([42; 64]));
    assert_eq!(registry.pending_phone_identity_import(), None);
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_failed_import_leaves_no_installation_and_keeps_the_review_for_a_retry() {
    let root = Root::new();
    let failing = Registry::with_initial_connections(|| {
        Err(prns_host_runtime::connections::Error::WorkerFailed)
    });
    let selection = failing
        .retain_phone_identity_import(root.review(&[42; 64]))
        .unwrap();
    assert!(matches!(
        failing.prepare_retained_phone_identity_import(&root.0, &selection.id),
        Err(AppBootstrapError::Connections { .. })
    ));
    assert!(!root.installation().exists());
    assert!(!root.staging().exists());
    assert_eq!(
        failing.pending_phone_identity_import(),
        Some(selection.clone())
    );
    failing.cancel_phone_identity_import(&selection.id).unwrap();

    let registry = Registry::with_initial_connections(no_profiles);
    let selection = registry
        .retain_phone_identity_import(root.review(&[42; 64]))
        .unwrap();
    let owner = registry
        .prepare_retained_phone_identity_import(&root.0, &selection.id)
        .unwrap();
    wait(owner.ready()).unwrap();
    assert_eq!(root.controller_hash(), hash_of([42; 64]));
    wait(registry.shutdown().unwrap().wait()).unwrap();
}

#[test]
fn a_review_whose_installation_closed_before_it_was_released_stays_until_a_reset() {
    let root = Root::new();
    let registry = Registry::with_initial_connections(no_profiles);
    let reviewed = root.review(&[42; 64]);
    let selection = registry
        .retain_phone_identity_import(Arc::clone(&reviewed))
        .unwrap();
    let owner = registry
        .prepare_retained_phone_identity_import(&root.0, &selection.id)
        .unwrap();
    wait(registry.shutdown().unwrap().wait()).unwrap();
    assert_eq!(local(&owner), ServiceLocalStatus::Closed);
    assert_eq!(
        registry.pending_phone_identity_import(),
        Some(selection.clone())
    );
    assert!(matches!(
        registry.cancel_phone_identity_import(&selection.id),
        Err(PhoneIdentityImportError::Busy)
    ));
    assert!(matches!(
        registry.retain_phone_identity_import(reviewed),
        Err(PhoneIdentityImportError::Busy)
    ));
    assert!(matches!(
        registry.prepare_retained_phone_identity_import(&root.0, &selection.id),
        Err(AppBootstrapError::ImportRequiresNewInstallation)
    ));
    wait(registry.reset(registry.prepare_reset().unwrap())).unwrap();
    assert_eq!(registry.pending_phone_identity_import(), None);
    assert!(!root.installation().exists());
    assert!(matches!(
        registry.prepare_retained_phone_identity_import(&root.0, &selection.id),
        Err(AppBootstrapError::StaleImportReview)
    ));
}
