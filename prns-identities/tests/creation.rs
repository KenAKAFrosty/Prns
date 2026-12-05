#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::drop_non_drop)]
#![cfg(unix)]

use prns_identities::creation::{
    CreateError, CreateOutcome, CreateRequestId, CreateRequestScope, NewIdentity,
};
use prns_identities::{Error as IdentityError, IdentitySecretKey, IdentityStore, NewKey};
use prns_identities_core::{
    Catalog, Command, CommandDigest, Coordinator, DesiredState, Fault, LocalIdentityId, Metadata,
    OperationResult, OperationState, ServiceId, ServiceSet,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

type Disk = IdentityStore<4, 8, 2>;
type State = Catalog<4, 8, 2>;
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "prns-create-evidence-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        assert!(!root.exists());
        drop(Disk::create_new(&root).unwrap());
        Self(root)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn intent() -> NewIdentity<'static, 2> {
    NewIdentity {
        key: NewKey::Generate,
        metadata: Metadata::new("Weather station", None).unwrap(),
        services: ServiceSet::empty(),
    }
}
fn request(scope: CreateRequestScope, request_number: u8) -> CreateRequestId {
    CreateRequestId {
        scope,
        nonce: [request_number; 32],
    }
}
fn with_core<T>(root: &Path, f: impl FnOnce(&mut Disk, &mut Coordinator<'_, 4, 8, 2>) -> T) -> T {
    let mut disk = Disk::open(root).unwrap();
    let mut working = State::unloaded();
    let mut staging = working.clone();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    f(&mut disk, &mut core)
}
fn scope(root: &Path) -> CreateRequestScope {
    Disk::open(root).unwrap().creation_scope()
}
fn created(outcome: CreateOutcome) -> LocalIdentityId {
    let OperationResult::Created { identity } = outcome.result else {
        panic!("expected a created identity, got {:?}", outcome.result);
    };
    identity
}
fn key_bytes(root: &Path) -> Option<Vec<u8>> {
    let mut paths: Vec<_> = fs::read_dir(root.join("keys"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    assert!(paths.len() <= 1);
    paths.first().map(|path| fs::read(path).unwrap())
}

#[test]
fn same_request_recovers_after_pruning_restart_and_metadata_changes() {
    let root = Root::new();
    let id = request(scope(root.path()), 1);
    let first = with_core(root.path(), |disk, core| {
        let first = disk.create_or_recover(core, id, intent()).unwrap();
        let identity = created(first);
        let record = *core.identity(identity).unwrap();
        assert_eq!(record.desired, DesiredState::Paused);
        assert_eq!(record.services, ServiceSet::empty());
        assert_eq!(core.snapshot().operations().count(), 0);
        assert_eq!(core.snapshot().completed_floor(), first.operation.sequence);
        core.update_metadata(
            disk,
            record.metadata_guard(),
            Metadata::new("Renamed locally", None).unwrap(),
        )
        .unwrap();
        assert_eq!(disk.create_or_recover(core, id, intent()).unwrap(), first);
        assert_eq!(
            core.identity(identity).unwrap().metadata.local_label(),
            "Renamed locally"
        );
        first
    });
    let key = key_bytes(root.path()).unwrap();
    with_core(root.path(), |disk, core| {
        assert_eq!(disk.create_or_recover(core, id, intent()).unwrap(), first);
        assert_eq!(core.snapshot().identities().count(), 1);
        assert_eq!(core.snapshot().issued_sequence(), first.operation.sequence);
    });
    assert!(key_bytes(root.path()).unwrap() == key);
}

#[test]
fn full_intent_conflicts_and_foreign_future_scopes_never_allocate() {
    let root = Root::new();
    let id = request(scope(root.path()), 2);
    with_core(root.path(), |disk, core| {
        let first = disk.create_or_recover(core, id, intent()).unwrap();
        let mut changed = intent();
        changed.services = ServiceSet::new(&[ServiceId(17)]).unwrap();
        assert!(matches!(
            disk.create_or_recover(core, id, changed),
            Err(CreateError::Conflict)
        ));
        changed = intent();
        changed.metadata = Metadata::new("Other label", None).unwrap();
        assert!(matches!(
            disk.create_or_recover(core, id, changed),
            Err(CreateError::Conflict)
        ));
        let other = IdentitySecretKey::new([9; 64]);
        changed = intent();
        changed.key = NewKey::Import(&other);
        assert!(matches!(
            disk.create_or_recover(core, id, changed),
            Err(CreateError::Conflict)
        ));
        let mut future = id;
        future.scope.epoch += 1;
        assert!(matches!(
            disk.create_or_recover(core, future, intent()),
            Err(CreateError::FutureScope)
        ));
        let mut foreign = id;
        foreign.scope.incarnation[0] ^= 1;
        assert!(matches!(
            disk.create_or_recover(core, foreign, intent()),
            Err(CreateError::ForeignCatalog)
        ));
        assert_eq!(core.snapshot().issued_sequence(), first.operation.sequence);
    });
    let other = Root::new();
    with_core(other.path(), |disk, core| {
        assert!(matches!(
            disk.create_or_recover(core, id, intent()),
            Err(CreateError::ForeignCatalog)
        ));
        assert_eq!(core.snapshot().identities().count(), 0);
    });
}

#[test]
fn evidence_capacity_never_evicts_results_or_implicitly_rotates_scope() {
    type Small = IdentityStore<2, 2, 0>;
    let root = Root::new();
    let child = root.path().join("small");
    let mut disk = Small::create_new(&child).unwrap();
    let initial = disk.creation_scope();
    let mut working = Catalog::<2, 2, 0>::unloaded();
    let mut staging = working.clone();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    let generated = NewIdentity {
        key: NewKey::Generate,
        metadata: Metadata::new("Sensor", None).unwrap(),
        services: ServiceSet::empty(),
    };
    let first = disk
        .create_or_recover(&mut core, request(initial, 1), generated)
        .unwrap();
    created(first);
    let stored = key_bytes(&child).unwrap();
    let mut secret = IdentitySecretKey::new([0; 64]);
    secret.copy_from_slice(&stored[56..120]);
    let mut imported = generated;
    imported.key = NewKey::Import(&secret);
    disk.create_or_recover(&mut core, request(initial, 2), imported)
        .unwrap();
    let issued = core.snapshot().issued_sequence();
    assert!(matches!(
        disk.create_or_recover(&mut core, request(initial, 3), imported),
        Err(CreateError::Capacity)
    ));
    assert_eq!(disk.creation_scope(), initial);
    assert_eq!(core.snapshot().issued_sequence(), issued);
    assert_eq!(
        disk.create_or_recover(&mut core, request(initial, 1), generated)
            .unwrap(),
        first
    );
    let next = disk
        .retire_creations(&mut core, &[request(initial, 1)])
        .unwrap();
    disk.create_or_recover(&mut core, request(next, 3), imported)
        .unwrap();
    assert!(matches!(
        disk.create_or_recover(&mut core, request(initial, 1), generated),
        Err(CreateError::Expired)
    ));
    assert_eq!(core.snapshot().identities().count(), 1);
}

#[test]
fn unrelated_core_result_fences_native_pruning_until_its_caller_prunes() {
    let root = Root::new();
    let id = request(scope(root.path()), 1);
    with_core(root.path(), |disk, core| {
        let mut direct_intent = intent();
        direct_intent.metadata = Metadata::new("Independent Rust caller", None).unwrap();
        let command = Command::Create(direct_intent.intent());
        let direct = core
            .reserve(disk, command, CommandDigest([71; 32]))
            .unwrap();
        core.begin(disk, direct, &command).unwrap();
        let ticket = core.action(direct).unwrap().unwrap().ticket();
        let key = disk.publish_key(core, ticket, NewKey::Generate).unwrap();
        let direct_result = core.ack_key(disk, ticket, key).unwrap();
        let native = disk.create_or_recover(core, id, intent()).unwrap();
        assert_eq!(
            core.resume(direct, &command).unwrap(),
            OperationState::Completed(direct_result)
        );
        assert_eq!(core.snapshot().completed_floor(), 0);
        assert!(matches!(
            disk.retire_creations(core, &[id]),
            Err(CreateError::PruningBlocked)
        ));
        assert_eq!(disk.creation_scope(), id.scope);
        assert_eq!(disk.create_or_recover(core, id, intent()).unwrap(), native);
        assert_eq!(
            core.resume(direct, &command).unwrap(),
            OperationState::Completed(direct_result)
        );

        // Only the independent caller can confirm and prune its own result.
        core.prune_completed(disk, direct.sequence).unwrap();
        assert_eq!(disk.create_or_recover(core, id, intent()).unwrap(), native);
        assert_eq!(core.snapshot().completed_floor(), native.operation.sequence);
        assert_eq!(core.snapshot().operations().count(), 0);
        assert_eq!(
            disk.retire_creations(core, &[id]).unwrap().epoch,
            id.scope.epoch + 1
        );
        assert!(matches!(
            disk.create_or_recover(core, id, intent()),
            Err(CreateError::Expired)
        ));
        assert_eq!(core.snapshot().identities().count(), 2);
    });
}

#[test]
fn failed_request_publication_poisons_until_reload_without_losing_retry_identity() {
    let root = Root::new();
    let id = request(scope(root.path()), 1);
    with_core(root.path(), |disk, core| {
        fs::create_dir(root.path().join("catalog.next")).unwrap();
        assert!(matches!(
            disk.create_or_recover(core, id, intent()),
            Err(CreateError::Storage(IdentityError::UnsafePath))
        ));
        assert!(core.is_poisoned());
        assert_eq!(core.snapshot().issued_sequence(), 0);
        assert!(key_bytes(root.path()).is_none());
        assert!(matches!(
            disk.create_or_recover(core, id, intent()),
            Err(CreateError::Storage(IdentityError::Authority(
                Fault::Poisoned
            )))
        ));
        fs::remove_dir(root.path().join("catalog.next")).unwrap();
        core.reload(disk).unwrap();
        let result = disk.create_or_recover(core, id, intent()).unwrap();
        assert_eq!(disk.create_or_recover(core, id, intent()).unwrap(), result);
        assert_eq!(core.snapshot().identities().count(), 1);
    });
}

#[test]
fn corrupt_catalog_is_left_in_place() {
    let root = Root::new();
    let path = root.path().join("catalog.bin");
    let current = fs::read(&path).unwrap();
    fs::write(&path, &current[..current.len() - 1]).unwrap();
    assert!(matches!(
        Disk::open(root.path()),
        Err(IdentityError::Corrupt)
    ));
    assert!(fs::read(&path).unwrap() == current[..current.len() - 1]);
    assert!(matches!(
        Disk::create_new(root.path()),
        Err(IdentityError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
}
