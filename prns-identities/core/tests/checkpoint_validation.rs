#![allow(clippy::unwrap_used, clippy::panic)]

use core::convert::Infallible;

use prns_identities_core::{
    validate_catalog, Action, Catalog, CatalogFields, Command, CommandDigest, Coordinator,
    CreateRequest, DependencyReport, DesiredState, Error, Fault, IdentityHash, KeySource, Metadata,
    OverwriteError, PendingTransition, ServiceDependency, ServiceId, ServiceSet, Storage,
    TransitionPhase, TransitionTarget, VerifiedKey,
};

type State = Catalog<3, 8, 2>;
type Fields<'a> = CatalogFields<'a, 3, 8, 2>;
const INCARNATION: [u8; 16] = [0x92; 16];

/// Holds a valid checkpoint and damages it on every load, the way a decoder
/// would see damaged bytes.
struct Disk {
    saved: State,
    damage: fn(&mut Fields<'_>),
    writes: usize,
}

impl Disk {
    fn new(saved: State) -> Self {
        Self {
            saved,
            damage: |_| {},
            writes: 0,
        }
    }
}

fn fill(fields: &mut Fields<'_>, from: &State) {
    *fields.format = from.format();
    *fields.incarnation = from.incarnation();
    *fields.revision = from.revision();
    *fields.session = from.session();
    *fields.issued_sequence = from.issued_sequence();
    *fields.completed_floor = from.completed_floor();
    *fields.identities = *from.identity_slots();
    *fields.operations = *from.operation_slots();
}

impl Storage<3, 8, 2> for Disk {
    type Error = Fault;

    fn load(&mut self, into: &mut State) -> Result<(), Fault> {
        let (saved, damage) = (&self.saved, self.damage);
        into.overwrite(|fields| {
            fill(fields, saved);
            damage(fields);
            Ok::<(), Infallible>(())
        })
        .map_err(|error| match error {
            OverwriteError::Invalid(fault) => fault,
            OverwriteError::Fill(never) => match never {},
        })
    }

    fn compare_and_store(&mut self, expected: u64, next: &State) -> Result<(), Fault> {
        if self.saved.revision() != expected {
            return Err(Fault::StaleSession);
        }
        self.writes += 1;
        self.saved.copy_from(next);
        Ok(())
    }
}

fn populated() -> State {
    let mut disk = Disk::new(State::new(INCARNATION).unwrap());
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    for (label, byte) in [("Weather", 1), ("Irrigation", 2)] {
        let command = Command::Create(CreateRequest {
            source: KeySource::Generate,
            metadata: Metadata::new(label, None).unwrap(),
            services: ServiceSet::new(&[ServiceId(7)]).unwrap(),
        });
        let token = core
            .reserve(&mut disk, command, CommandDigest([byte; 32]))
            .unwrap();
        core.begin(&mut disk, token, &command).unwrap();
        let action = core.action(token).unwrap().unwrap();
        let Action::PublishKey { key_reference, .. } = action else {
            panic!("creation must request a key");
        };
        core.ack_key(
            &mut disk,
            action.ticket(),
            VerifiedKey {
                key_reference,
                public_hash: IdentityHash::new([byte; 16]),
            },
        )
        .unwrap();
    }
    disk.saved
}

#[test]
fn malformed_checkpoints_never_gain_authority_or_overwrite_evidence() {
    let valid = populated();
    let damages: &[fn(&mut Fields<'_>)] = &[
        |s| *s.format += 1,
        |s| *s.completed_floor = *s.issued_sequence + 1,
        |s| s.identities[1].as_mut().unwrap().id = s.identities[0].unwrap().id,
        |s| s.identities[1].as_mut().unwrap().public_hash = s.identities[0].unwrap().public_hash,
        |s| {
            s.identities[1].as_mut().unwrap().key_reference = s.identities[0].unwrap().key_reference
        },
        |s| s.identities[0].as_mut().unwrap().id.incarnation = [0x11; 16],
        |s| s.identities[0].as_mut().unwrap().id.sequence = 0,
        |s| s.identities[0].as_mut().unwrap().services.entries = [Some(ServiceId(7)); 2],
        |s| s.operations[1].as_mut().unwrap().token = s.operations[0].unwrap().token,
        |s| s.operations[0].as_mut().unwrap().token.incarnation = [0x22; 16],
        |s| s.operations[0].as_mut().unwrap().token.sequence = *s.issued_sequence + 1,
        |s| s.operations[0] = None,
        |s| {
            let Command::Create(ref mut create) = s.operations[0].as_mut().unwrap().command else {
                panic!("fixture operation must create an identity");
            };
            create.source = KeySource::Import {
                expected_hash: IdentityHash::new([0xef; 16]),
            };
        },
        |s| {
            let token = s.operations[0].unwrap().token;
            s.identities[0].as_mut().unwrap().pending = Some(PendingTransition {
                operation: token,
                target: TransitionTarget::Retire,
                phase: TransitionPhase::Quiescing,
            });
        },
    ];
    for (index, damage) in damages.iter().enumerate() {
        let mut disk = Disk {
            damage: *damage,
            ..Disk::new(valid.clone())
        };
        let mut working = State::unloaded();
        let mut staging = State::unloaded();
        let result = Coordinator::open(&mut disk, &mut working, &mut staging);
        assert!(
            matches!(result, Err(Error::Storage(Fault::InvalidCatalog))),
            "damage {index} was not rejected"
        );
        assert_eq!(
            working,
            State::unloaded(),
            "damage {index} left a loaded buffer"
        );
        assert_eq!(disk.writes, 0, "must validate before a session write");
        assert_eq!(disk.saved, valid, "must retain the stored evidence");
    }
}

/// Copies without validating, so only the coordinator's own check stands
/// between an unloaded buffer and a session write.
struct Unvalidated {
    saved: State,
    writes: usize,
}

impl Storage<3, 8, 2> for Unvalidated {
    type Error = ();

    fn load(&mut self, into: &mut State) -> Result<(), ()> {
        into.copy_from(&self.saved);
        Ok(())
    }

    fn compare_and_store(&mut self, _: u64, next: &State) -> Result<(), ()> {
        self.writes += 1;
        self.saved.copy_from(next);
        Ok(())
    }
}

#[test]
fn opening_an_unloaded_buffer_is_rejected_without_a_write() {
    let mut disk = Unvalidated {
        saved: State::unloaded(),
        writes: 0,
    };
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    assert!(matches!(
        Coordinator::open(&mut disk, &mut working, &mut staging),
        Err(Error::Fault(Fault::InvalidCatalog))
    ));
    assert_eq!(disk.writes, 0);
    assert_eq!(disk.saved, State::unloaded());
}

#[test]
fn opening_at_counter_exhaustion_does_not_wrap_or_write() {
    let damages: [fn(&mut Fields<'_>); 2] = [
        |s| {
            *s.revision = u64::MAX;
            *s.session = u64::MAX;
        },
        |s| {
            *s.revision = u64::MAX;
            *s.session = 1;
        },
    ];
    for damage in damages {
        let saved = State::new(INCARNATION).unwrap();
        let mut disk = Disk {
            damage,
            ..Disk::new(saved.clone())
        };
        let mut working = State::unloaded();
        let mut staging = State::unloaded();
        let result = Coordinator::open(&mut disk, &mut working, &mut staging);
        assert!(matches!(result, Err(Error::Fault(Fault::Exhausted))));
        assert_eq!(disk.writes, 0);
        assert_eq!(disk.saved, saved);
    }
}

#[test]
fn retained_retirement_evidence_cannot_restore_an_enabled_or_older_identity() {
    let mut disk = Disk::new(populated());
    let mut working = State::unloaded();
    let mut staging = State::unloaded();
    let mut core = Coordinator::open(&mut disk, &mut working, &mut staging).unwrap();
    let id = core.snapshot().identities().next().unwrap().id;
    let report = DependencyReport::new(&[ServiceDependency::clear(ServiceId(7), 1)], 0).unwrap();
    let prepared = core.prepare(id, TransitionTarget::Retire, report).unwrap();
    let command = Command::Transition(prepared);
    let token = core
        .reserve(&mut disk, command, CommandDigest([0x44; 32]))
        .unwrap();
    core.begin(&mut disk, token, &command).unwrap();
    let ticket = core.action(token).unwrap().unwrap().ticket();
    core.ack_quiesced(&mut disk, ticket, report).unwrap();
    let valid = disk.saved.clone();
    assert_eq!(validate_catalog(&valid), Ok(()));
    assert_eq!(
        valid.identities().next().unwrap().lifecycle_revision,
        prepared.identity.lifecycle_revision + 1,
        "the older-revision damage below relies on a single increment"
    );

    let damages: [fn(&mut Fields<'_>); 3] = [
        |s| s.identities[0].as_mut().unwrap().desired = DesiredState::Enabled,
        |s| {
            let record = s.identities[0].as_mut().unwrap();
            record.lifecycle_revision -= 1;
        },
        |s| {
            s.identities[0].as_mut().unwrap().services = ServiceSet::new(&[ServiceId(8)]).unwrap();
        },
    ];
    for damage in damages {
        let mut disk = Disk {
            damage,
            ..Disk::new(valid.clone())
        };
        assert!(matches!(
            Coordinator::open(&mut disk, &mut working, &mut staging),
            Err(Error::Storage(Fault::InvalidCatalog))
        ));
        assert_eq!(disk.writes, 0);
    }
}
