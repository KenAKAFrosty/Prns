#![allow(clippy::unwrap_used, clippy::panic)]

use super::{
    AnnounceKey, Configuration, Error as AnnounceError, FileAnnounceScheduler,
    InterfaceAvailability, Interval, Jitter, Millis, MonotonicMillis, Reservation, STATE_FILE,
    STATE_STAGE_FILE,
};
use crate::files::Family;
use crate::tests::{interrupted, renamed, stop_at, truncate, TestRoot, BOUNDARIES};
use crate::Error;
use prns_identities_core::{LocalIdentityId, ServiceId};
use std::fs;
use std::path::Path;

type Announces = FileAnnounceScheduler<4>;

fn announce_key() -> AnnounceKey {
    AnnounceKey {
        identity: LocalIdentityId {
            incarnation: [8; 16],
            sequence: 1,
        },
        service: ServiceId(1),
    }
}

/// An owner with one automatic announce whose first attempt was reserved
/// before a restart, so its next attempt is due at 60 s.
fn announces_after_one_attempt(root: &Path) -> Announces {
    let start = MonotonicMillis::new(0);
    let mut owner = Announces::create_new(root, start, None).unwrap();
    let configuration = Configuration {
        channels: 3,
        interval: Interval::Every(Millis::new(900_000)),
        enabled: true,
    };
    owner
        .configure(announce_key(), configuration, start, None)
        .unwrap();
    owner
        .reserve_next(start, None, InterfaceAvailability::Eligible, Jitter::new(0))
        .unwrap()
        .unwrap();
    drop(owner);
    Announces::open(root, start, None).unwrap()
}

fn reserve_second(owner: &mut Announces) -> Result<Option<Reservation>, AnnounceError<Error>> {
    owner.reserve_next(
        MonotonicMillis::new(60_000),
        None,
        InterfaceAvailability::Eligible,
        Jitter::new(0),
    )
}

#[test]
fn announce_reservation_interrupted_at_each_boundary_keeps_the_old_or_the_new_state() {
    let reference = TestRoot::new();
    let mut owner = announces_after_one_attempt(reference.path());
    let before = *owner.snapshot();
    reserve_second(&mut owner).unwrap().unwrap();
    let after = *owner.snapshot();
    assert_eq!(after.last_sequence, before.last_sequence + 1);
    drop(owner);
    let reopen = |root: &Path| Announces::open(root, MonotonicMillis::new(0), None);
    for boundary in BOUNDARIES {
        for torn in [false, true] {
            let root = TestRoot::new();
            let mut owner = announces_after_one_attempt(root.path());
            assert_eq!(*owner.snapshot(), before);
            owner.interrupt_with(stop_at(Family::AnnounceState, boundary));
            match reserve_second(&mut owner) {
                Err(AnnounceError::Storage(error)) => interrupted::<()>(Err(error)),
                Err(AnnounceError::Fault(fault)) => panic!("{fault:?}"),
                Ok(_) => panic!("the reservation was not interrupted"),
            }
            drop(owner);
            let state = root.path().join(STATE_FILE);
            if torn {
                truncate(&if renamed(boundary) {
                    state.clone()
                } else {
                    root.path().join(STATE_STAGE_FILE)
                });
            }
            let torn_bytes = fs::read(&state).unwrap();
            match (renamed(boundary), torn) {
                (false, _) => {
                    assert_eq!(
                        *reopen(root.path()).unwrap().snapshot(),
                        before,
                        "{boundary:?}"
                    );
                }
                (true, false) => {
                    assert_eq!(
                        *reopen(root.path()).unwrap().snapshot(),
                        after,
                        "{boundary:?}"
                    );
                }
                (true, true) => {
                    assert!(matches!(
                        reopen(root.path()),
                        Err(AnnounceError::Storage(Error::Corrupt))
                    ));
                    assert_eq!(fs::read(&state).unwrap(), torn_bytes);
                }
            }
        }
    }
}
