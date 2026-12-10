#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use prns_storage::{OwnerEvent, OwnerProgress, Worker};
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(3);

#[test]
fn clients_share_one_input_allowance_until_the_accepted_job_finishes() {
    let released = Arc::new(AtomicBool::new(false));
    let gate = released.clone();
    let (wake_tx, wake_rx) = mpsc::sync_channel(1);
    let (held_tx, held_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let mut worker = Worker::<owned::OwnerJob<ServiceCommand>, ()>::start(
        "group-input-fixture",
        NonZeroUsize::new(8).unwrap(),
        move |inbox| {
            wake_tx.send(inbox.progress_waker()).unwrap();
            let mut held = None;
            inbox.run_owned(|event, _| {
                if let OwnerEvent::Job(job) = event {
                    assert!(held.is_none());
                    held = Some(job);
                    held_tx.send(()).unwrap();
                }
                if gate.load(Ordering::Acquire) && held.is_some() {
                    drop(held.take());
                    done_tx.send(()).unwrap();
                }
                if held.is_some() {
                    OwnerProgress::Pending
                } else {
                    OwnerProgress::Drained
                }
            });
            Ok(())
        },
    )
    .unwrap();
    let input_bytes = (std::mem::size_of::<groups::Job>() + 4) as u64;
    let submission = Submission::new(
        owned::Commands::from_lane(worker.client()),
        SubmissionState::new(
            groups::InputBudget::new(groups::ClientLimits {
                max_job_bytes: input_bytes,
                max_pending_job_bytes: input_bytes,
            })
            .unwrap(),
        )
        .unwrap(),
    );
    let identity = core::IdentityReference {
        id: core::LocalIdentityId {
            incarnation: [1; 16],
            sequence: 1,
        },
        public_hash: core::IdentityHash::new([2; 16]),
    };
    let first = client(submission.clone(), identity);
    let request = || groups::Request {
        id: groups::create_request_id().unwrap(),
        original_scope: None,
        intent: groups::Intent::Create {
            title: "held".into(),
            profile: groups::GroupProfile::default(),
        },
    };
    let context = groups::ExecutionContext {
        clock: prns_groups_core::ClockReading::Unknown,
    };
    drop(first.admit_execute(request(), context).unwrap());
    held_rx.recv_timeout(WAIT).unwrap();
    let second = client(submission.clone(), identity);
    assert!(matches!(
        second.admit_execute(request(), context),
        Err(groups::ApiError::Busy)
    ));
    released.store(true, Ordering::Release);
    wake_rx.recv_timeout(WAIT).unwrap().wake();
    done_rx.recv_timeout(WAIT).unwrap();
    // The lane had room throughout. Only the job finishing frees the
    // allowance; dropping its waiter or making another client does not.
    drop(second.admit_execute(request(), context).unwrap());
    done_rx.recv_timeout(WAIT).unwrap();
    worker.close().unwrap();
    let after_close = client(submission, identity);
    for _ in 0..2 {
        assert!(
            matches!(
                after_close.admit_execute(request(), context),
                Err(groups::ApiError::Unavailable)
            ),
            "a refused submission must give its input allowance back"
        );
    }
}

#[test]
fn an_identity_has_one_commit_wake_while_any_of_its_clients_lives() {
    let identity = |n| core::IdentityReference {
        id: core::LocalIdentityId {
            incarnation: [n; 16],
            sequence: 1,
        },
        public_hash: core::IdentityHash::new([n; 16]),
    };
    let wakes = CommitWakes::default();
    let alice = wakes.get(identity(1));
    let bob = wakes.get(identity(2));
    assert!(Arc::ptr_eq(&alice, &wakes.get(identity(1))));
    assert!(!Arc::ptr_eq(&alice, &bob));
    // With no client left, the next one gets a fresh wake and the entry of
    // the identity without clients goes.
    let released = Arc::downgrade(&alice);
    drop((alice, bob));
    let alice = wakes.get(identity(1));
    assert!(released.upgrade().is_none());
    assert_eq!(wakes.0.lock().unwrap().len(), 1);
    assert!(Arc::ptr_eq(&alice, &wakes.get(identity(1))));
}
