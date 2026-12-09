#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(unix)]

use prns_core::identity::{IdentityHash, PrivateIdentityMaterial};
use prns_identities::keys::KeyOwner;
use prns_identities::{Error, IdentitySecretKey};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("prns-key-owner-{}-{id}", std::process::id()));
        assert!(!root.exists());
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entries(root: &Path) -> Vec<String> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    entries
}

#[test]
fn creates_one_private_key_without_catalog_and_reopens_same_identity() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let public = owner.public_identity();
    let expected = owner.identity_hash();
    let before = fs::read(root.path().join("identity.key")).unwrap();
    assert_eq!(entries(root.path()), ["identity.key", "owner.lock"]);
    assert!(owner.root().is_absolute());
    assert_eq!(public.identity_hash(), expected);
    assert_eq!(
        fs::metadata(root.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for name in ["identity.key", "owner.lock"] {
        assert_eq!(
            fs::metadata(root.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let signature = owner.lease().material().sign(b"native telemetry");
    public.verify(b"native telemetry", &signature).unwrap();
    drop(owner);
    let reopened = KeyOwner::open_existing(root.path(), expected).unwrap();
    assert_eq!(reopened.public_identity(), public);
    assert!(fs::read(root.path().join("identity.key")).unwrap() == before);
}

#[test]
fn wrong_identity_fails_without_replacing_key_or_retaining_lock() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    let mut wrong = *expected.as_bytes();
    wrong[0] ^= 1;
    drop(owner);
    let before = fs::read(root.path().join("identity.key")).unwrap();
    assert!(matches!(
        KeyOwner::open_existing(root.path(), IdentityHash::new(wrong)),
        Err(Error::KeyMismatch)
    ));
    assert!(fs::read(root.path().join("identity.key")).unwrap() == before);
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());
}

#[test]
fn live_owner_and_cloned_leases_exclude_another_owner_until_last_drop() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    let first = owner.lease();
    let second = first.clone();
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::Busy)
    ));
    drop(owner);
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::Busy)
    ));
    drop(first);
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::Busy)
    ));
    let signature = second.material().sign(b"leased domain work");
    second
        .public_identity()
        .verify(b"leased domain work", &signature)
        .unwrap();
    assert_eq!(second.identity_hash(), expected);
    drop(second);
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());
}

#[test]
fn caller_failure_does_not_release_a_domains_retained_key() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    let public = owner.public_identity();
    let lease = owner.lease();
    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker = std::thread::spawn(move || {
        worker_barrier.wait();
        lease.material().sign(b"accepted before caller failure")
    });
    // The invoking caller can fail or disappear independently of accepted work.
    drop(owner);
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::Busy)
    ));
    barrier.wait();
    let signature = worker.join().unwrap();
    public
        .verify(b"accepted before caller failure", &signature)
        .unwrap();
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());
}

#[test]
fn create_never_reinitializes_an_existing_directory() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    drop(owner);
    let before = fs::read(root.path().join("identity.key")).unwrap();
    assert!(matches!(
        KeyOwner::create_new(root.path()),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(fs::read(root.path().join("identity.key")).unwrap() == before);
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());

    let empty = TestRoot::new();
    fs::create_dir(empty.path()).unwrap();
    assert!(matches!(
        KeyOwner::create_new(empty.path()),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(entries(empty.path()).is_empty());
}

#[test]
fn a_missing_key_is_never_generated_or_taken_from_a_stage() {
    let root = TestRoot::new();
    let expected = IdentityHash::new([7; 16]);
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(!root.path().exists());

    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    drop(owner);
    let path = root.path().join("identity.key");
    let pending = root.path().join("identity.pending");
    fs::rename(&path, &pending).unwrap();
    let before = fs::read(&pending).unwrap();
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::MissingKey)
    ));
    assert!(matches!(
        KeyOwner::recover_creation(root.path()),
        Err(Error::MissingKey)
    ));
    assert!(!path.exists());
    assert!(fs::read(&pending).unwrap() == before);
    fs::remove_file(&pending).unwrap();
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::MissingKey)
    ));
    assert_eq!(entries(root.path()), ["owner.lock"]);
}

#[test]
fn a_corrupt_key_is_left_in_place() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    drop(owner);
    let path = root.path().join("identity.key");
    let original = fs::read(&path).unwrap();
    for invalid in [original[..original.len() - 1].to_vec(), {
        let mut invalid = original.clone();
        invalid[56] ^= 1;
        invalid
    }] {
        fs::write(&path, &invalid).unwrap();
        assert!(matches!(
            KeyOwner::open_existing(root.path(), expected),
            Err(Error::Corrupt)
        ));
        assert!(matches!(
            KeyOwner::recover_creation(root.path()),
            Err(Error::Corrupt)
        ));
        assert!(fs::read(&path).unwrap() == invalid);
    }
    fs::write(&path, &original).unwrap();
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());
}

#[test]
fn unsafe_key_permissions_and_symlink_are_rejected_without_changes() {
    let root = TestRoot::new();
    let owner = KeyOwner::create_new(root.path()).unwrap();
    let expected = owner.identity_hash();
    drop(owner);
    let path = root.path().join("identity.key");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::UnsafePermissions)
    ));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let moved = root.path().join("moved.key");
    fs::rename(&path, &moved).unwrap();
    symlink(&moved, &path).unwrap();
    assert!(matches!(
        KeyOwner::open_existing(root.path(), expected),
        Err(Error::UnsafePath)
    ));
    assert!(fs::symlink_metadata(&path)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
#[ignore = "runs only as the child process of another_process_cannot_take_the_lock"]
fn child_process_opens_the_key() {
    let root = std::env::var_os("PRNS_IDENTITIES_TEST_ROOT").unwrap();
    assert!(matches!(KeyOwner::recover_creation(root), Err(Error::Busy)));
}

#[test]
fn another_process_cannot_take_the_lock() {
    let root = TestRoot::new();
    let _owner = KeyOwner::create_new(root.path()).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_process_opens_the_key", "--ignored"])
        .env("PRNS_IDENTITIES_TEST_ROOT", root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[test]
fn lost_creation_reply_recovers_public_evidence_and_the_exact_key() {
    let root = TestRoot::new();
    // The caller loses the return value before retaining any public identity.
    drop(KeyOwner::create_new(root.path()).unwrap());
    let before = fs::read(root.path().join("identity.key")).unwrap();
    let recovered = KeyOwner::recover_creation(root.path()).unwrap();
    let public = recovered.public_identity();
    let expected = recovered.identity_hash();
    assert!(matches!(
        KeyOwner::recover_creation(root.path()),
        Err(Error::Busy)
    ));
    drop(recovered);
    let again = KeyOwner::recover_creation(root.path()).unwrap();
    assert_eq!(again.public_identity(), public);
    assert!(fs::read(root.path().join("identity.key")).unwrap() == before);
    drop(again);
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());
}

#[test]
fn creation_recovery_never_initializes_an_absent_directory() {
    let root = TestRoot::new();
    assert!(matches!(
        KeyOwner::recover_creation(root.path()),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(!root.path().exists());
}

#[test]
fn imported_key_keeps_exact_secret_and_never_replaces_an_existing_root() {
    let root = TestRoot::new();
    let secret = IdentitySecretKey::new([42; 64]);
    let expected = PrivateIdentityMaterial::from(secret.clone()).identity_hash();
    let owner = KeyOwner::create_imported(root.path(), &secret).unwrap();
    assert_eq!(owner.identity_hash(), expected);
    assert!(owner.lease().material().as_bytes().as_slice() == secret.as_ref());
    drop(owner);
    let before = fs::read(root.path().join("identity.key")).unwrap();
    assert!(matches!(
        KeyOwner::create_imported(root.path(), &secret),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    let recovered = KeyOwner::recover_import(root.path(), &secret).unwrap();
    assert!(recovered.lease().material().as_bytes().as_slice() == secret.as_ref());
    drop(recovered);
    drop(KeyOwner::open_existing(root.path(), expected).unwrap());
    assert!(fs::read(root.path().join("identity.key")).unwrap() == before);
}

#[test]
fn import_recovery_requires_the_exact_secret_even_when_the_hash_matches() {
    let root = TestRoot::new();
    let secret = IdentitySecretKey::new([42; 64]);
    let expected = PrivateIdentityMaterial::from(secret.clone()).identity_hash();
    drop(KeyOwner::create_imported(root.path(), &secret).unwrap());
    let key = root.path().join("identity.key");
    let before = fs::read(&key).unwrap();
    // X25519 clears these scalar bits, so two different secrets can share an
    // identity hash; only the bytes show which one was imported.
    let mut other = secret.clone();
    other[0] ^= 1;
    assert_eq!(
        PrivateIdentityMaterial::from(other.clone()).identity_hash(),
        expected
    );
    assert!(matches!(
        KeyOwner::recover_import(root.path(), &other),
        Err(Error::KeyMismatch)
    ));
    assert!(fs::read(&key).unwrap() == before);
    let owner = KeyOwner::recover_import(root.path(), &secret).unwrap();
    assert!(owner.lease().material().as_bytes().as_slice() == secret.as_ref());
}

#[test]
fn import_recovery_never_populates_missing_or_corrupt_key_state() {
    let root = TestRoot::new();
    let secret = IdentitySecretKey::new([42; 64]);
    assert!(matches!(
        KeyOwner::recover_import(root.path(), &secret),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(!root.path().exists());
    drop(KeyOwner::create_imported(root.path(), &secret).unwrap());
    let key = root.path().join("identity.key");
    fs::write(&key, [0; 7]).unwrap();
    assert!(matches!(
        KeyOwner::recover_import(root.path(), &secret),
        Err(Error::Corrupt)
    ));
    assert_eq!(fs::read(&key).unwrap(), [0; 7]);
    fs::remove_file(&key).unwrap();
    assert!(matches!(
        KeyOwner::recover_import(root.path(), &secret),
        Err(Error::MissingKey)
    ));
    assert_eq!(entries(root.path()), ["owner.lock"]);
}
