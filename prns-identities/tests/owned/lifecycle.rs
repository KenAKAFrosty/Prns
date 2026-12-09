//! Opening, reopening and the operation journal of an identity-only owner.
use crate::sensor::SENSOR;
use crate::support::{admit, begin, completed, create, eventually, options, wait, Only, Root};
use prns_identities::api::Command;
use prns_identities::owned::{Error, IdentityOnly, Owner};
use prns_identities_core::{
    ApiError, CommandDigest, DesiredState, Fault, IdentityHash, IdentityReference, OperationResult,
    OperationState, RuntimeStatus, ServiceFailure, ServiceSet, SubmissionFailure, TransitionTarget,
};
use prns_identities_runtime as rt;
use std::num::NonZeroUsize;

#[test]
fn identity_only_owner_reopens_enabled_without_implicit_activation_and_preserves_exact_reference() {
    let root = Root::new();
    let owner = Only::create_new(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    let client = owner.client();
    let identity = create(&client, 1, ServiceSet::empty());
    let reference = identity.reference();
    let (token, prepared) = begin(&client, &identity, TransitionTarget::Enable);
    assert!(matches!(
        completed(&client, token, prepared.clone()),
        OperationResult::Enabled { .. }
    ));
    let before = wait(identity.snapshot()).unwrap();
    assert_eq!(before.runtime, RuntimeStatus::Running);
    assert!(matches!(
        Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)),
        Err(Error::Store(prns_identities::Error::Busy))
    ));
    let done = owner.close();
    wait(done.clone()).unwrap();
    wait(done).unwrap();
    assert_eq!(
        wait(identity.snapshot()),
        Err(ApiError::Submission {
            reason: SubmissionFailure::Closed
        })
    );
    drop(owner);
    let owner = Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    let identity = owner.client().identity(reference).unwrap();
    let after = wait(identity.snapshot()).unwrap();
    assert_eq!(after.identity, before.identity);
    assert_eq!(after.identity.desired, DesiredState::Enabled);
    assert_eq!(after.runtime, RuntimeStatus::Unavailable);
    let wrong = owner
        .client()
        .identity(IdentityReference {
            public_hash: IdentityHash::new([9; 16]),
            ..reference
        })
        .unwrap();
    assert_eq!(
        wait(wrong.recover()),
        Err(ApiError::Authority {
            reason: Fault::IdentityChanged
        })
    );
    wait(identity.recover()).unwrap();
    eventually("recovered identity did not run", || {
        wait(identity.snapshot()).unwrap().runtime == RuntimeStatus::Running
    });
    wait(owner.close()).unwrap();
}

#[test]
fn unknown_configured_service_is_unavailable_and_reopen_never_initializes_it() {
    let root = Root::new();
    let owner = Only::create_new(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    let client = owner.client();
    let identity = create(&client, 1, ServiceSet::new(&[SENSOR]).unwrap());
    assert_eq!(
        wait(identity.prepare(TransitionTarget::Enable)),
        Err(ApiError::Driver {
            reason: ServiceFailure::Unavailable(0)
        })
    );
    let diagnostic = owner.diagnostics().latest().unwrap();
    assert_eq!(diagnostic.identity, Some(identity.reference()));
    assert!(matches!(
        &*diagnostic.error,
        Error::Driver(rt::Fault::UnsupportedService)
    ));
    let before = wait(identity.snapshot()).unwrap().identity;
    wait(owner.close()).unwrap();
    drop(owner);
    let owner = Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    let after = wait(
        owner
            .client()
            .identity(before.reference())
            .unwrap()
            .snapshot(),
    )
    .unwrap()
    .identity;
    assert_eq!(before, after);
    assert!(!root
        .0
        .join(format!("sensor-{}", before.id.sequence))
        .exists());
    wait(owner.close()).unwrap();
}

#[test]
fn failed_start_preserves_store_and_invalid_capacity_has_no_file_effect() {
    let invalid = Root::new();
    let mut configuration = options();
    configuration.queue_capacity = NonZeroUsize::new(1025).unwrap();
    assert!(matches!(
        Only::create_new(&invalid.0, configuration, |_| Ok(IdentityOnly)),
        Err(Error::InvalidOptions)
    ));
    assert!(!invalid.0.exists());
    let root = Root::new();
    assert!(matches!(
        Only::create_new(&root.0, options(), |_| Err(rt::Fault::UnsupportedService)),
        Err(Error::Driver(rt::Fault::UnsupportedService))
    ));
    assert!(root.0.join("catalog.bin").exists());
    assert!(matches!(
        Only::create_new(&root.0, options(), |_| Ok(IdentityOnly)),
        Err(Error::Store(prns_identities::Error::Io(error)))
            if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    let reopened = Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    assert_eq!(wait(reopened.client().identities()), Ok(Vec::new()));
    wait(reopened.close()).unwrap();
}

#[test]
fn atomic_stop_uses_protected_journal_capacity_and_recovers_a_dropped_reply() {
    type Small = Owner<1, 8, 4, 16, IdentityOnly>;
    let root = Root::new();
    let owner = Small::create_new(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    let client = owner.client();
    let identity = create(&client, 1, ServiceSet::empty());
    let mut ordinary_full = false;
    for value in 1..10 {
        let prepared = wait(identity.prepare(TransitionTarget::Enable)).unwrap();
        match wait(client.reserve(prepared.clone(), CommandDigest([value; 32]))) {
            Ok(token) => {
                wait(identity.begin(token, prepared.clone())).unwrap();
                completed(&client, token, prepared.clone());
            }
            Err(error) => {
                assert_eq!(
                    error,
                    ApiError::Authority {
                        reason: Fault::CapacityExceeded
                    }
                );
                ordinary_full = true;
                break;
            }
        }
    }
    assert!(ordinary_full);
    let prepared = wait(identity.prepare(TransitionTarget::Pause)).unwrap();
    assert_eq!(
        wait(client.reserve(prepared.clone(), CommandDigest([12; 32]))),
        Err(ApiError::Authority {
            reason: Fault::CapacityExceeded
        })
    );
    drop(admit(
        identity.apply_stop(prepared.clone(), CommandDigest([13; 32])),
    ));
    // The ordinary queue and the control queue run independently. Wait for
    // the accepted stop to reach the journal before retrying the lost reply.
    eventually("accepted stop was not journaled", || {
        wait(client.operations()).unwrap().iter().any(|operation| {
            operation.token.digest == CommandDigest([13; 32])
                && operation.command == Command::Transition(prepared.clone())
        })
    });
    let token = wait(identity.apply_stop(prepared.clone(), CommandDigest([13; 32]))).unwrap();
    assert!(matches!(
        completed(&client, token, prepared.clone()),
        OperationResult::Paused { .. }
    ));
    assert_eq!(
        wait(identity.apply_stop(prepared.clone(), CommandDigest([13; 32]))),
        Ok(token)
    );
    wait(client.prune_completed(token.sequence)).unwrap();
    assert_eq!(
        wait(client.operation(token, Command::Transition(prepared.clone()))),
        Err(ApiError::Authority {
            reason: Fault::ReplayExpired
        })
    );
    let (enabled, prepared) = begin(&client, &identity, TransitionTarget::Enable);
    assert!(matches!(
        completed(&client, enabled, prepared.clone()),
        OperationResult::Enabled { .. }
    ));
    wait(owner.close()).unwrap();
}

#[test]
fn lost_inert_reservation_reply_is_queryable_and_explicitly_cancelled_before_pruning() {
    let root = Root::new();
    let owner = Only::create_new(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    let client = owner.client();
    let identity = create(&client, 1, ServiceSet::empty());
    let prepared = wait(identity.prepare(TransitionTarget::Enable)).unwrap();
    let digest = CommandDigest([22; 32]);
    drop(admit(client.reserve(prepared.clone(), digest)));
    let token = wait(client.find_reserved(Command::Transition(prepared.clone()), digest))
        .unwrap()
        .unwrap();
    assert_eq!(
        wait(client.operation(token, Command::Transition(prepared.clone()))),
        Ok(OperationState::Reserved)
    );
    assert!(wait(client.operations())
        .unwrap()
        .iter()
        .any(|operation| operation.token == token));
    assert_eq!(
        wait(identity.snapshot()).unwrap().identity.desired,
        DesiredState::Paused
    );
    assert_eq!(
        wait(client.prune_completed(token.sequence)),
        Err(ApiError::Authority {
            reason: Fault::CannotPrunePending
        })
    );
    wait(client.cancel_reserved(token)).unwrap();
    wait(client.prune_completed(token.sequence)).unwrap();
    assert_eq!(
        wait(client.operation(token, Command::Transition(prepared.clone()))),
        Err(ApiError::Authority {
            reason: Fault::ReplayExpired
        })
    );
    wait(owner.close()).unwrap();
}
