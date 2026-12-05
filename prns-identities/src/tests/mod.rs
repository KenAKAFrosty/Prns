//! Interruption tests: each stops a publication at one boundary, leaving the
//! files as a crash there would, then checks what a fresh open recovers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::creation::{CreateError, CreateOutcome, CreateRequestId, NewIdentity};
use crate::files::{Boundary, CatalogChange, Family, Interrupt};
use crate::keys::KeyOwner;
use crate::{
    Error, IdentitySecretKey, IdentityStore, NewKey, CATALOG_FILE, CATALOG_STAGE_FILE,
    KEYS_DIRECTORY,
};
use prns_identities_core::{
    Catalog, Coordinator, Fault, KeyReference, Metadata, OperationResult, ServiceId, ServiceSet,
    Storage,
};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

type Disk = IdentityStore<4, 8, 2>;
type State = Catalog<4, 8, 2>;
type Events = Arc<Mutex<Vec<(Family, Boundary)>>>;

static NEXT_ROOT: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct TestRoot(PathBuf);
impl TestRoot {
    pub(crate) fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("prns-identities-unit-{}-{id}", std::process::id())))
    }
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
    fn partial(&self) -> PathBuf {
        let mut name = self.0.as_os_str().to_os_string();
        name.push(".partial");
        PathBuf::from(name)
    }
}
impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir_all(self.partial());
    }
}

fn recording(events: &Events) -> Interrupt {
    let events = Arc::clone(events);
    Interrupt::at(move |family, boundary| {
        events.lock().unwrap().push((family, boundary));
        false
    })
}

fn stop_at_event(index: usize) -> Interrupt {
    let seen = AtomicUsize::new(0);
    Interrupt::at(move |_, _| seen.fetch_add(1, Ordering::Relaxed) == index)
}

pub(crate) fn stop_at(family: Family, boundary: Boundary) -> Interrupt {
    Interrupt::at(move |seen_family, seen_boundary| {
        seen_family == family && seen_boundary == boundary
    })
}

pub(crate) fn renamed(boundary: Boundary) -> bool {
    match boundary {
        Boundary::StageWritten | Boundary::StageSynced => false,
        Boundary::Renamed | Boundary::DirectorySynced => true,
    }
}

pub(crate) fn truncate(path: &Path) {
    let length = fs::metadata(path).unwrap().len();
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(length / 2)
        .unwrap();
}

pub(crate) fn interrupted<T>(result: crate::Result<T>) {
    match result {
        Err(Error::Io(error)) => assert_eq!(error.kind(), std::io::ErrorKind::Other),
        Err(error) => panic!("expected an interruption, got {error}"),
        Ok(_) => panic!("expected an interruption"),
    }
}

pub(crate) const BOUNDARIES: [Boundary; 4] = [
    Boundary::StageWritten,
    Boundary::StageSynced,
    Boundary::Renamed,
    Boundary::DirectorySynced,
];

#[test]
fn catalog_write_interrupted_at_each_boundary_keeps_the_old_or_the_new_catalog() {
    for boundary in BOUNDARIES {
        for torn in [false, true] {
            let root = TestRoot::new();
            drop(Disk::create_new(root.path()).unwrap());
            let mut before = State::unloaded();
            Disk::open(root.path()).unwrap().load(&mut before).unwrap();
            let mut disk = Disk::open_with(
                root.path(),
                stop_at(Family::Catalog(CatalogChange::Update), boundary),
            )
            .unwrap();
            let mut working = State::unloaded();
            let mut staging = State::unloaded();
            match Coordinator::open(&mut disk, &mut working, &mut staging) {
                Err(prns_identities_core::Error::Storage(error)) => interrupted::<()>(Err(error)),
                Err(prns_identities_core::Error::Fault(fault)) => panic!("{fault}"),
                Ok(_) => panic!("the session write was not interrupted"),
            }
            drop(disk);
            let catalog = root.path().join(CATALOG_FILE);
            if torn {
                truncate(&if renamed(boundary) {
                    catalog.clone()
                } else {
                    root.path().join(CATALOG_STAGE_FILE)
                });
            }
            let torn_bytes = fs::read(&catalog).unwrap();
            match (renamed(boundary), torn) {
                (false, _) => {
                    let mut after = State::unloaded();
                    Disk::open(root.path()).unwrap().load(&mut after).unwrap();
                    assert_eq!(after, before, "{boundary:?}");
                }
                (true, false) => {
                    let mut after = State::unloaded();
                    Disk::open(root.path()).unwrap().load(&mut after).unwrap();
                    assert_eq!(after, staging, "{boundary:?}");
                    assert_eq!(
                        (after.revision(), after.session()),
                        (before.revision() + 1, before.session() + 1)
                    );
                }
                (true, true) => {
                    assert!(matches!(Disk::open(root.path()), Err(Error::Corrupt)));
                    assert_eq!(fs::read(&catalog).unwrap(), torn_bytes);
                }
            }
        }
    }
}

fn request(disk: &Disk) -> CreateRequestId {
    CreateRequestId {
        scope: disk.creation_scope(),
        nonce: [1; 32],
    }
}

fn identity(key: NewKey<'_>) -> NewIdentity<'_, 2> {
    NewIdentity {
        key,
        metadata: Metadata::new("Weather station", None).unwrap(),
        services: ServiceSet::new(&[ServiceId(17)]).unwrap(),
    }
}

fn create(
    root: &Path,
    interrupt: Interrupt,
    key: NewKey<'_>,
) -> Result<CreateOutcome, CreateError> {
    let mut disk = Disk::open_with(root, interrupt)?;
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging)?;
    let request = request(&disk);
    disk.create_or_recover(&mut core, request, identity(key))
}

/// Every key file in the store, as (file name, bytes), sorted by name.
fn key_files(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(root.join(KEYS_DIRECTORY))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

fn creation_events(key: NewKey<'_>) -> Vec<(Family, Boundary)> {
    let root = TestRoot::new();
    drop(Disk::create_new(root.path()).unwrap());
    let events = Events::default();
    create(root.path(), recording(&events), key).unwrap();
    let events = events.lock().unwrap().clone();
    events
}

/// The one identity in the catalog and the hash stored in its key file.
fn created_identity(root: &Path) -> (prns_identities_core::IdentityRecord<2>, [u8; 16]) {
    let mut catalog = State::unloaded();
    Disk::open(root).unwrap().load(&mut catalog).unwrap();
    let identities: Vec<_> = catalog.identities().copied().collect();
    assert_eq!(identities.len(), 1);
    let files = key_files(root);
    assert_eq!(
        files.len(),
        1,
        "{:?}",
        files.iter().map(|f| &f.0).collect::<Vec<_>>()
    );
    assert!(files[0].0.ends_with(".key"));
    let hash: [u8; 16] = files[0].1[40..56].try_into().unwrap();
    (identities[0], hash)
}

#[test]
fn generated_creation_interrupted_anywhere_recovers_one_identity_with_one_key() {
    let events = creation_events(NewKey::Generate);
    assert!(events.contains(&(Family::Key, Boundary::StageWritten)));
    for (index, event) in events.iter().enumerate() {
        let stage_exists = matches!(
            event,
            (Family::Key, Boundary::StageWritten | Boundary::StageSynced)
        );
        for torn in [false, true] {
            if torn && !stage_exists {
                continue;
            }
            let root = TestRoot::new();
            drop(Disk::create_new(root.path()).unwrap());
            match create(root.path(), stop_at_event(index), NewKey::Generate) {
                Err(CreateError::Storage(error)) => interrupted::<()>(Err(error)),
                Err(error) => panic!("{event:?}: {error}"),
                Ok(_) => panic!("{event:?} was not interrupted"),
            }
            let before = key_files(root.path());
            if torn {
                let stage = before
                    .iter()
                    .find(|file| file.0.ends_with(".pending"))
                    .unwrap();
                truncate(&root.path().join(KEYS_DIRECTORY).join(&stage.0));
            }
            let outcome = create(root.path(), Interrupt::default(), NewKey::Generate).unwrap();
            let (record, hash) = created_identity(root.path());
            assert_eq!(
                outcome.result,
                OperationResult::Created {
                    identity: record.id
                },
                "{event:?}"
            );
            assert_eq!(record.public_hash.as_bytes(), &hash);
            let after = key_files(root.path());
            match (before.as_slice(), torn) {
                ([(_, bytes)], false) => assert_eq!(&after[0].1, bytes, "{event:?}: key replaced"),
                ([(_, bytes)], true) => assert_ne!(&after[0].1, bytes),
                ([], _) => {}
                (files, _) => panic!("{event:?}: unexpected key files {}", files.len()),
            }
        }
    }
}

#[test]
fn torn_import_stage_fails_closed_until_the_creation_is_abandoned() {
    let secret = IdentitySecretKey::new([42; 64]);
    for boundary in [Boundary::StageWritten, Boundary::StageSynced] {
        let root = TestRoot::new();
        drop(Disk::create_new(root.path()).unwrap());
        match create(
            root.path(),
            stop_at(Family::Key, boundary),
            NewKey::Import(&secret),
        ) {
            Err(CreateError::Storage(error)) => interrupted::<()>(Err(error)),
            Err(error) => panic!("{error}"),
            Ok(_) => panic!("the key publication was not interrupted"),
        }
        let files = key_files(root.path());
        assert_eq!(files.len(), 1);
        let stage = root.path().join(KEYS_DIRECTORY).join(&files[0].0);
        truncate(&stage);
        let torn = fs::read(&stage).unwrap();
        assert!(matches!(
            create(root.path(), Interrupt::default(), NewKey::Import(&secret)),
            Err(CreateError::Storage(Error::Corrupt))
        ));
        assert_eq!(fs::read(&stage).unwrap(), torn);

        let mut disk = Disk::open(root.path()).unwrap();
        let mut working = State::unloaded();
        let mut staging = State::unloaded();
        let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
        let request = request(&disk);
        let abandoned = disk.abandon_creation(&mut core, request).unwrap();
        assert_eq!(abandoned.result, OperationResult::Abandoned);
        assert_eq!(key_files(root.path()), Vec::new());
        assert_eq!(
            disk.abandon_creation(&mut core, request).unwrap(),
            abandoned
        );
        assert_eq!(
            disk.create_or_recover(&mut core, request, identity(NewKey::Import(&secret)))
                .unwrap(),
            abandoned
        );
        assert_eq!(core.snapshot().identities().count(), 0);
        let scope = disk.retire_creations(&mut core, &[request]).unwrap();
        let retry = CreateRequestId {
            scope,
            nonce: [2; 32],
        };
        let created = disk
            .create_or_recover(&mut core, retry, identity(NewKey::Import(&secret)))
            .unwrap();
        let record = *core.snapshot().identities().next().unwrap();
        assert_eq!(
            created.result,
            OperationResult::Created {
                identity: record.id
            }
        );
        assert_eq!(record.public_hash, crate::vault::hash(&secret));
    }
}

#[test]
fn only_a_creation_waiting_for_its_key_can_be_abandoned() {
    let root = TestRoot::new();
    let mut disk = Disk::create_new(root.path()).unwrap();
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    let request = request(&disk);
    assert!(matches!(
        disk.abandon_creation(&mut core, request),
        Err(CreateError::UnknownRequest)
    ));
    disk.create_or_recover(&mut core, request, identity(NewKey::Generate))
        .unwrap();
    assert!(matches!(
        disk.abandon_creation(&mut core, request),
        Err(CreateError::Authority(Fault::NotAwaitingKey))
    ));
    assert_eq!(key_files(root.path()).len(), 1);
}

fn root_events(create: impl Fn(&Path, Interrupt) -> crate::Result<()>) -> Vec<(Family, Boundary)> {
    let root = TestRoot::new();
    let events = Events::default();
    create(root.path(), recording(&events)).unwrap();
    let events = events.lock().unwrap().clone();
    events
}

fn check_root_creation(
    create: impl Fn(&Path, Interrupt) -> crate::Result<()>,
    open: impl Fn(&Path) -> crate::Result<()>,
) {
    let events = root_events(&create);
    assert_eq!(
        events[events.len() - 4..],
        BOUNDARIES.map(|boundary| (Family::Root, boundary))
    );
    for (index, event) in events.iter().enumerate() {
        let root = TestRoot::new();
        interrupted(create(root.path(), stop_at_event(index)));
        match event {
            (Family::Root, boundary) if renamed(*boundary) => {
                open(root.path()).unwrap();
                assert!(!root.partial().exists());
                assert!(matches!(
                    create(root.path(), Interrupt::default()),
                    Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
                ));
            }
            (Family::Root | Family::Catalog(_) | Family::Key, _) => {
                assert!(!root.path().exists(), "{event:?}");
                assert!(root.partial().exists(), "{event:?}");
                create(root.path(), Interrupt::default()).unwrap();
                assert!(!root.partial().exists());
                open(root.path()).unwrap();
            }
            (Family::RetainedKey | Family::AnnounceState, _) => panic!("{event:?}"),
        }
    }
}

#[test]
fn interrupted_store_creation_leaves_nothing_at_the_root_and_can_be_repeated() {
    check_root_creation(
        |path, interrupt| Disk::create_with(path, interrupt).map(drop),
        |path| {
            let mut catalog = State::unloaded();
            Disk::open(path)?.load(&mut catalog)?;
            assert_eq!(catalog.revision(), 0);
            Ok(())
        },
    );
}

#[test]
fn interrupted_key_owner_creation_leaves_nothing_at_the_root_and_can_be_repeated() {
    check_root_creation(
        |path, interrupt| KeyOwner::create(path, NewKey::Generate, &interrupt).map(drop),
        |path| KeyOwner::recover_creation(path).map(drop),
    );
}

#[test]
fn a_partial_root_locked_by_another_creator_is_left_alone() {
    let root = TestRoot::new();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(root.partial())
        .unwrap();
    let lock = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.partial().join(crate::files::LOCK_FILE))
        .unwrap();
    lock.try_lock().unwrap();
    assert!(matches!(Disk::create_new(root.path()), Err(Error::Busy)));
    assert!(matches!(
        KeyOwner::create_new(root.path()),
        Err(Error::Busy)
    ));
    assert!(root.partial().exists());
    drop(lock);
    drop(Disk::create_new(root.path()).unwrap());
    assert!(!root.partial().exists());
}

#[test]
fn retained_key_record_interrupted_at_each_boundary_keeps_pruning_fenced() {
    for boundary in BOUNDARIES {
        let root = TestRoot::new();
        let mut disk = Disk::create_new(root.path()).unwrap();
        let mut working = State::unloaded();
        let mut staging = State::unloaded();
        let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
        let digest = prns_identities_core::CommandDigest([9; 32]);
        let generate = prns_identities_core::Command::Create(identity(NewKey::Generate).intent());
        let first = core.reserve(&mut disk, generate, digest).unwrap();
        core.begin(&mut disk, first, &generate).unwrap();
        let first = core.action(first).unwrap().unwrap().ticket();
        let first_key = disk.publish_key(&core, first, NewKey::Generate).unwrap();
        let files = key_files(root.path());
        let mut secret = IdentitySecretKey::new([0; 64]);
        secret.copy_from_slice(&files[0].1[56..120]);
        // An import of the same key, begun before the generated key is recorded.
        let duplicate =
            prns_identities_core::Command::Create(identity(NewKey::Import(&secret)).intent());
        let token = core.reserve(&mut disk, duplicate, digest).unwrap();
        core.begin(&mut disk, token, &duplicate).unwrap();
        let ticket = core.action(token).unwrap().unwrap().ticket();
        let OperationResult::Created { identity: existing } =
            core.ack_key(&mut disk, first, first_key).unwrap()
        else {
            panic!("the generated key was not recorded");
        };
        let key = disk
            .publish_key(&core, ticket, NewKey::Import(&secret))
            .unwrap();
        assert_eq!(
            core.ack_key(&mut disk, ticket, key).unwrap(),
            OperationResult::Existing { identity: existing }
        );
        let reference: KeyReference = key.key_reference;
        drop(disk);

        let mut disk =
            Disk::open_with(root.path(), stop_at(Family::RetainedKey, boundary)).unwrap();
        let core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
        interrupted(disk.account_retained_key(&core, token, reference));
        drop(disk);

        let mut disk = Disk::open(root.path()).unwrap();
        let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
        assert!(matches!(
            core.prune_completed(&mut disk, token.sequence),
            Err(prns_identities_core::Error::Fault(Fault::UnaccountedKey))
        ));
        disk.account_retained_key(&core, token, reference).unwrap();
        core.acknowledge_retained_key(&mut disk, token, reference)
            .unwrap();
        core.prune_completed(&mut disk, token.sequence).unwrap();
        assert_eq!(key_files(root.path()).len(), 2);
    }
}

#[test]
fn dropping_the_store_releases_its_lock_even_with_a_duplicated_descriptor() {
    let root = TestRoot::new();
    let store = Disk::create_new(root.path()).unwrap();
    // A child forked by another thread briefly shares the lock's open file
    // description; try_clone gives the same sharing without forking.
    let inherited = store._lock.0.try_clone().unwrap();
    assert!(matches!(Disk::open(root.path()), Err(Error::Busy)));
    drop(store);
    let reopened = Disk::open(root.path());
    drop(inherited);
    assert!(reopened.is_ok(), "the duplicated descriptor kept the lock");
}

#[test]
fn metadata_policy_checks_only_new_requests() {
    let root = TestRoot::new();
    let mut disk = Disk::create_new(root.path()).unwrap();
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    let request = request(&disk);
    let reject = |_: Metadata| Err(Fault::InvalidMetadata);
    assert!(matches!(
        disk.create_or_recover_validated(&mut core, request, identity(NewKey::Generate), reject),
        Err(CreateError::Authority(Fault::InvalidMetadata))
    ));
    assert_eq!(key_files(root.path()), Vec::new());
    let created = disk
        .create_or_recover(&mut core, request, identity(NewKey::Generate))
        .unwrap();
    let recovered = disk
        .create_or_recover_validated(&mut core, request, identity(NewKey::Generate), reject)
        .unwrap();
    assert_eq!(recovered, created);
}

fn with_core<T>(
    root: &Path,
    interrupt: Interrupt,
    f: impl FnOnce(&mut Disk, &mut Coordinator<'_, 4, 8, 2>) -> T,
) -> T {
    let mut disk = Disk::open_with(root, interrupt).unwrap();
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    f(&mut disk, &mut core)
}

#[test]
fn retiring_expires_unused_ids_but_keeps_an_unfinished_request() {
    let root = TestRoot::new();
    drop(Disk::create_new(root.path()).unwrap());
    let initial = Disk::open(root.path()).unwrap().creation_scope();
    let done = CreateRequestId {
        scope: initial,
        nonce: [1; 32],
    };
    let pending = CreateRequestId {
        scope: initial,
        nonce: [2; 32],
    };
    let unused = CreateRequestId {
        scope: initial,
        nonce: [3; 32],
    };
    let secret = IdentitySecretKey::new([31; 64]);
    with_core(root.path(), Interrupt::default(), |disk, core| {
        disk.create_or_recover(core, done, identity(NewKey::Generate))
            .unwrap();
    });
    with_core(
        root.path(),
        stop_at(Family::Key, Boundary::StageSynced),
        |disk, core| {
            assert!(matches!(
                disk.create_or_recover(core, pending, identity(NewKey::Import(&secret))),
                Err(CreateError::Storage(Error::Io(_)))
            ));
        },
    );
    let next = with_core(root.path(), Interrupt::default(), |disk, core| {
        assert!(matches!(
            disk.retire_creations(core, &[pending]),
            Err(CreateError::Pending)
        ));
        assert!(matches!(
            disk.retire_creations(core, &[done, pending]),
            Err(CreateError::Pending)
        ));
        assert_eq!(disk.creation_scope(), initial);
        let next = disk.retire_creations(core, &[done]).unwrap();
        assert_eq!(
            next,
            crate::creation::CreateRequestScope {
                incarnation: initial.incarnation,
                epoch: initial.epoch + 1
            }
        );
        assert_eq!(disk.retire_creations(core, &[done]).unwrap(), next);
        assert!(matches!(
            disk.create_or_recover(core, done, identity(NewKey::Generate)),
            Err(CreateError::Expired)
        ));
        assert!(matches!(
            disk.create_or_recover(core, unused, identity(NewKey::Generate)),
            Err(CreateError::Expired)
        ));
        next
    });
    with_core(root.path(), Interrupt::default(), |disk, core| {
        let recovered = disk
            .create_or_recover(core, pending, identity(NewKey::Import(&secret)))
            .unwrap();
        let record = *core
            .snapshot()
            .identities()
            .find(|record| record.public_hash == crate::vault::hash(&secret))
            .unwrap();
        assert_eq!(
            recovered.result,
            OperationResult::Created {
                identity: record.id
            }
        );
        assert_eq!(core.snapshot().identities().count(), 2);
        assert_eq!(disk.creation_scope(), next);
    });
}

#[test]
fn retirement_interrupted_at_each_boundary_keeps_the_old_or_the_new_scope() {
    for boundary in BOUNDARIES {
        let root = TestRoot::new();
        drop(Disk::create_new(root.path()).unwrap());
        let id = request(&Disk::open(root.path()).unwrap());
        let outcome = with_core(root.path(), Interrupt::default(), |disk, core| {
            disk.create_or_recover(core, id, identity(NewKey::Generate))
                .unwrap()
        });
        with_core(
            root.path(),
            stop_at(Family::Catalog(CatalogChange::CreateRetire), boundary),
            |disk, core| {
                assert!(matches!(
                    disk.retire_creations(core, &[id]),
                    Err(CreateError::Storage(Error::Io(_)))
                ));
            },
        );
        with_core(root.path(), Interrupt::default(), |disk, core| {
            let retried = disk.create_or_recover(core, id, identity(NewKey::Generate));
            if renamed(boundary) {
                assert!(matches!(retried, Err(CreateError::Expired)), "{boundary:?}");
            } else {
                assert_eq!(retried.unwrap(), outcome, "{boundary:?}");
            }
            assert_eq!(core.snapshot().identities().count(), 1);
            assert_eq!(
                core.snapshot().issued_sequence(),
                outcome.operation.sequence
            );
            let next = disk.retire_creations(core, &[id]).unwrap();
            assert_eq!(next.epoch, id.scope.epoch + 1);
        });
    }
}
