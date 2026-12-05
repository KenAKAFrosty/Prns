#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use prns_identities::announces::{
    AnnounceKey, Configuration, Error, FileAnnounceScheduler, InterfaceAvailability, Interval,
    Jitter, Millis, MonotonicMillis, WallMillis,
};
use prns_identities::Error as StoreError;
use prns_identities_core::{LocalIdentityId, ServiceId};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

type Owner = FileAnnounceScheduler<4>;
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "prns-announce-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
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
fn at(milliseconds: u64) -> MonotonicMillis {
    MonotonicMillis::new(milliseconds)
}
fn configuration(channels: u64, interval: Option<u64>, enabled: bool) -> Configuration {
    Configuration {
        channels,
        interval: interval.map_or(Interval::Manual, |every| {
            Interval::Every(Millis::new(every))
        }),
        enabled,
    }
}
fn key(id: u64) -> AnnounceKey {
    AnnounceKey {
        identity: LocalIdentityId {
            incarnation: [8; 16],
            sequence: id,
        },
        service: ServiceId(1),
    }
}

#[test]
fn exclusive_owner_partial_results_and_unfinished_reservations_survive_restart() {
    let root = Root::new();
    let mut owner = Owner::create_new(root.path(), at(0), Some(WallMillis::new(100))).unwrap();
    assert!(matches!(
        Owner::open(root.path(), at(0), None),
        Err(Error::Storage(StoreError::Busy))
    ));
    owner
        .configure(key(1), configuration(3, Some(900_000), true), at(0), None)
        .unwrap();
    owner
        .configure(key(2), configuration(1, Some(900_000), true), at(0), None)
        .unwrap();
    let first = owner
        .reserve_next(at(0), None, InterfaceAvailability::Eligible, Jitter::new(0))
        .unwrap()
        .unwrap();
    owner.complete(first, 1, 2).unwrap();
    drop(owner);
    let mut owner = Owner::open(root.path(), at(0), None).unwrap();
    let attempt = owner.snapshot().entries[0].unwrap().last_attempt.unwrap();
    assert_eq!((attempt.requested_mask, attempt.failed_mask), (1, 2));
    assert!(owner
        .reserve_next(
            at(59_999),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0)
        )
        .unwrap()
        .is_none());
    let next = owner
        .reserve_next(
            at(60_000),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0),
        )
        .unwrap()
        .unwrap();
    assert_eq!(next.key(), key(2));
    drop(owner); // No completion; reservation still spends the budget.
    let mut owner = Owner::open(root.path(), at(500), None).unwrap();
    assert!(
        !owner.snapshot().entries[1]
            .unwrap()
            .last_attempt
            .unwrap()
            .completed
    );
    assert!(owner
        .reserve_next(
            at(60_499),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0)
        )
        .unwrap()
        .is_none());
    let recovered = owner
        .reserve_next(
            at(60_500),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0),
        )
        .unwrap()
        .unwrap();
    assert_eq!(recovered.sequence(), next.sequence() + 1);
    assert_eq!(recovered.key(), key(1));
}

#[test]
fn corrupt_missing_and_wrong_capacity_state_never_reinitialize() {
    let root = Root::new();
    drop(Owner::create_new(root.path(), at(0), None).unwrap());
    let path = root.path().join("state.bin");
    let original = fs::read(&path).unwrap();
    assert!(matches!(
        FileAnnounceScheduler::<3>::open(root.path(), at(0), None),
        Err(Error::Storage(StoreError::Bounds))
    ));
    for bad in [Vec::new(), original[..original.len() - 1].to_vec(), {
        let mut bad = original.clone();
        bad[20] ^= 1;
        bad
    }] {
        fs::write(&path, &bad).unwrap();
        assert!(matches!(
            Owner::open(root.path(), at(0), None),
            Err(Error::Storage(StoreError::Corrupt))
        ));
        assert_eq!(fs::read(&path).unwrap(), bad);
    }
    fs::remove_file(&path).unwrap();
    assert!(matches!(
        Owner::open(root.path(), at(0), None),
        Err(Error::Storage(StoreError::MissingCatalog))
    ));
    assert!(matches!(
        Owner::create_new(root.path(), at(0), None),
        Err(Error::Storage(StoreError::Io(error))) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(!path.exists());
}

#[test]
fn manual_pause_preferences_and_global_fairness_share_the_reopened_budget() {
    use prns_identities::announces::ManualRequest;
    let root = Root::new();
    let mut owner = Owner::create_new(root.path(), at(0), None).unwrap();
    for id in [1, 2] {
        owner
            .configure(key(id), configuration(3, None, true), at(0), None)
            .unwrap();
        assert_eq!(
            owner.request_manual(key(id), at(0), None).unwrap(),
            ManualRequest::Queued
        );
    }
    // Configured-but-offline interfaces spend neither pending intent nor budget.
    assert!(owner
        .reserve_next(
            at(0),
            None,
            InterfaceAvailability::Unavailable,
            Jitter::new(0)
        )
        .unwrap()
        .is_none());
    let first = owner
        .reserve_next(at(0), None, InterfaceAvailability::Eligible, Jitter::new(0))
        .unwrap()
        .unwrap();
    assert_eq!(first.key(), key(1));
    owner.complete(first, 1, 2).unwrap();
    // Pause discards coalesced work. Editing preferences/resuming cannot refund
    // the shared attempt, even for the other identity.
    owner
        .configure(key(2), configuration(3, None, false), at(1), None)
        .unwrap();
    assert_eq!(
        owner.request_manual(key(2), at(1), None).unwrap(),
        ManualRequest::Disabled
    );
    owner
        .configure(key(2), configuration(3, None, true), at(2), None)
        .unwrap();
    assert!(owner
        .reserve_next(
            at(60_000),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0)
        )
        .unwrap()
        .is_none());
    owner
        .configure(
            key(1),
            configuration(3, Some(900_000), true),
            at(60_000),
            None,
        )
        .unwrap();
    assert!(owner
        .reserve_next(
            at(60_000),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0)
        )
        .unwrap()
        .is_none());
    drop(owner);
    let mut owner = Owner::open(root.path(), at(0), None).unwrap();
    assert_eq!(
        owner.snapshot().entries[0].unwrap().configuration.interval,
        Interval::Every(Millis::new(900_000))
    );
    assert_eq!(
        owner.snapshot().entries[1].unwrap().configuration.interval,
        Interval::Manual
    );
    assert_eq!(
        owner.request_manual(key(2), at(0), None).unwrap(),
        ManualRequest::Throttled {
            retry_after: Millis::new(60_000)
        }
    );
    assert!(owner
        .reserve_next(
            at(59_999),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0)
        )
        .unwrap()
        .is_none());
    // The persisted round-robin cursor selects identity two before identity
    // one's automatic startup request. Restart cannot reset that fairness.
    let second = owner
        .reserve_next(
            at(60_000),
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0),
        )
        .unwrap()
        .unwrap();
    assert_eq!(second.key(), key(2));
    assert_eq!(second.sequence(), first.sequence() + 1);
}
