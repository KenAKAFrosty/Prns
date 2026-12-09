//! A driver's pending effects keep their keys, the store's lock and the
//! owner's close pending until they finish.
use crate::sensor::{Gate, Sensor, SensorFixture, SENSOR};
use crate::support::{
    admit, begin, completed, create, eventually, options, pending, settle, wait, Only, Root,
};
use prns_identities::api::Command;
use prns_identities::owned::{Error, IdentityOnly, Owner};
use prns_identities::IdentityStore;
use prns_identities_core::{
    ApiError, Catalog, CommandDigest, Coordinator, DependencyReport, DesiredState, OperationResult,
    OperationState, ServiceFailure, ServiceSet, TransitionTarget,
};
use prns_identities_runtime as rt;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::task::{Wake, Waker};

type SensorOwner = Owner<4, 32, 4, 16, Sensor>;

#[test]
fn pending_native_effects_keep_keys_and_catalog_lock_after_caller_and_close_observer_loss() {
    let root = Root::new();
    let domain = Root::new();
    std::fs::create_dir(&domain.0).unwrap();
    let fixture = SensorFixture {
        fail_drain: Arc::new(AtomicBool::new(true)),
        ..SensorFixture::new(domain.0.clone())
    };
    let owner = SensorOwner::create_new(&root.0, options(), fixture.factory()).unwrap();
    let client = owner.client();
    let identity = create(&client, 1, ServiceSet::empty());
    let (add, prepared) = begin(&client, &identity, TransitionTarget::AddService(SENSOR));
    assert!(matches!(
        completed(&client, add, prepared.clone()),
        OperationResult::ServiceAdded {
            service: SENSOR,
            ..
        }
    ));
    let prepared = wait(identity.prepare(TransitionTarget::Enable)).unwrap();
    let token = wait(client.reserve(prepared.clone(), CommandDigest([4; 32]))).unwrap();
    // The reply is dropped after the request is queued.
    drop(admit(identity.begin(token, prepared.clone())));
    eventually("activation did not start", || {
        fixture.started.load(Ordering::SeqCst)
    });
    assert_eq!(
        wait(identity.snapshot()).unwrap().identity.desired,
        DesiredState::Enabled
    );
    // Another identity makes progress while the first activation is pending.
    let second = create(&client, 2, ServiceSet::empty());
    let (other, other_command) = begin(&client, &second, TransitionTarget::Enable);
    assert!(matches!(
        completed(&client, other, other_command),
        OperationResult::Enabled { .. }
    ));
    let before = wait(identity.snapshot()).unwrap().identity;
    drop(owner.close());
    let diagnostics = owner.diagnostics();
    let mut completion = Box::pin(owner.close());
    drop(owner);
    assert!(pending(completion.as_mut()));
    assert!(matches!(
        Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)),
        Err(Error::Store(prns_identities::Error::Busy))
    ));
    // Releasing the gate wakes the worker through the factory's waker; nothing
    // is submitted to the queue.
    fixture.activation.release();
    eventually("drain failure was not recorded", || {
        diagnostics.latest().is_some()
    });
    let diagnostic = diagnostics.latest().unwrap();
    assert_eq!(diagnostic.identity, Some(identity.reference()));
    assert!(matches!(
        &*diagnostic.error,
        Error::Driver(rt::Fault::StorageNotReady)
    ));
    let public_drain_failure = diagnostic
        .error
        .api_error(|_| ServiceFailure::StorageUnavailable);
    assert_eq!(
        public_drain_failure,
        ApiError::Driver {
            reason: ServiceFailure::StorageUnavailable
        }
    );
    assert!(
        pending(completion.as_mut()),
        "a diagnostic is not cleanup evidence"
    );
    fixture.fail_drain.store(false, Ordering::SeqCst);
    settle();
    assert!(pending(completion.as_mut()));
    fixture.drain.release();
    settle();
    assert!(
        pending(completion.as_mut()),
        "close finished while the driver still held a key"
    );
    let retained = fixture.held.lock().unwrap().take().unwrap();
    assert_eq!(
        *retained.material().identity_hash().as_bytes(),
        *before.public_hash.as_bytes()
    );
    drop(retained);
    wait(completion).unwrap();
    let historical = diagnostics.latest().unwrap();
    assert_eq!(historical.identity, diagnostic.identity);
    assert_eq!(
        historical
            .error
            .api_error(|_| ServiceFailure::StorageUnavailable),
        public_drain_failure,
        "successful drainage must not erase the recorded failure"
    );
    // Closing drained the activation without completing it or changing the
    // saved enabled state.
    let reopened = SensorOwner::open_existing(&root.0, options(), fixture.factory()).unwrap();
    let identity = reopened.client().identity(before.reference()).unwrap();
    assert_eq!(wait(identity.snapshot()).unwrap().identity, before);
    wait(identity.recover()).unwrap();
    assert!(matches!(
        completed(&reopened.client(), token, prepared.clone()),
        OperationResult::Enabled { .. }
    ));
    fixture.held.lock().unwrap().take();
    wait(reopened.close()).unwrap();
}

#[test]
fn driver_panic_reports_failure_and_external_key_lease_keeps_exclusive_catalog_lock() {
    let root = Root::new();
    let domain = Root::new();
    std::fs::create_dir(&domain.0).unwrap();
    let fixture = SensorFixture {
        panic_activation: true,
        ..SensorFixture::new(domain.0.clone())
    };
    let owner = SensorOwner::create_new(&root.0, options(), fixture.factory()).unwrap();
    let client = owner.client();
    let identity = create(&client, 1, ServiceSet::empty());
    let (token, prepared) = begin(&client, &identity, TransitionTarget::AddService(SENSOR));
    completed(&client, token, prepared.clone());
    let prepared = wait(identity.prepare(TransitionTarget::Enable)).unwrap();
    let token = wait(client.reserve(prepared.clone(), CommandDigest([8; 32]))).unwrap();
    drop(admit(identity.begin(token, prepared.clone())));
    eventually("activation did not start", || {
        fixture.started.load(Ordering::SeqCst)
    });
    assert!(matches!(
        wait(owner.close()),
        Err(prns_storage::CloseError::Panicked)
    ));
    drop(owner);
    assert!(matches!(
        Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)),
        Err(Error::Store(prns_identities::Error::Busy))
    ));
    let key = fixture.held.lock().unwrap().take().unwrap();
    assert_eq!(
        *key.material().identity_hash().as_bytes(),
        *identity.reference().public_hash.as_bytes()
    );
    drop(key);
    let reopened = Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    assert_eq!(
        wait(
            reopened
                .client()
                .operation(token, Command::Transition(prepared.clone()))
        ),
        Ok(OperationState::Transitioning)
    );
    wait(reopened.close()).unwrap();
}

struct CountWake {
    inner: Waker,
    calls: Arc<AtomicUsize>,
}
impl Wake for CountWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.wake_by_ref();
    }
}

/// A factory whose sensor counts every wake of the owner's waker in `calls`.
fn counting(
    fixture: &SensorFixture,
    calls: &Arc<AtomicUsize>,
) -> impl FnOnce(Waker) -> Result<Sensor, rt::Fault> + Send + 'static {
    let fixture = fixture.clone();
    let calls = calls.clone();
    move |wake| Ok(fixture.sensor(Waker::from(Arc::new(CountWake { inner: wake, calls }))))
}

#[test]
fn recovery_cleanup_busy_waits_for_owned_wake_without_caller_pumping_or_spin() {
    let root = Root::new();
    let domain = Root::new();
    std::fs::create_dir(&domain.0).unwrap();
    let fixture = SensorFixture::new(domain.0.clone());
    fixture.activation.release();
    fixture.drain.release();
    let wakes = Arc::new(AtomicUsize::new(0));
    let owner = SensorOwner::create_new(&root.0, options(), counting(&fixture, &wakes)).unwrap();
    let catalog = owner.client();
    let first = create(&catalog, 81, ServiceSet::empty());
    let second = create(&catalog, 82, ServiceSet::empty());
    for identity in [&first, &second] {
        let (token, prepared) = begin(&catalog, identity, TransitionTarget::AddService(SENSOR));
        completed(&catalog, token, prepared);
        let (token, prepared) = begin(&catalog, identity, TransitionTarget::Enable);
        completed(&catalog, token, prepared);
    }
    let first_ref = first.reference();
    let second_ref = second.reference();
    fixture.held.lock().unwrap().take();
    wait(owner.close()).unwrap();
    // Simulate a process that stopped after accepting a pause and before
    // draining the service.
    let (stop, command) = {
        let mut disk = IdentityStore::<4, 32, 4>::open(&root.0).unwrap();
        let mut current = Catalog::<4, 32, 4>::unloaded();
        let mut staged = current.clone();
        let mut coordinator = Coordinator::open(&mut disk, &mut current, &mut staged).unwrap();
        let prepared = coordinator
            .prepare(
                second_ref.id,
                TransitionTarget::Pause,
                DependencyReport::new(&[Sensor::dependency()], 0).unwrap(),
            )
            .unwrap();
        let command = prns_identities_core::Command::Transition(prepared);
        let token = coordinator
            .reserve(&mut disk, command, CommandDigest([83; 32]))
            .unwrap();
        coordinator.begin(&mut disk, token, &command).unwrap();
        (token, Command::from(command))
    };
    let fixture = SensorFixture {
        drain: Arc::new(Gate::default()),
        ..fixture
    };
    fixture.started.store(false, Ordering::SeqCst);
    let owner = SensorOwner::open_existing(&root.0, options(), counting(&fixture, &wakes)).unwrap();
    let catalog = owner.client();
    let first = catalog.identity(first_ref).unwrap();
    let second = catalog.identity(second_ref).unwrap();
    wait(second.recover()).unwrap();
    eventually("retained cleanup did not start", || {
        fixture.drain.wake.lock().unwrap().is_some()
    });
    wait(first.recover()).unwrap();
    settle();
    assert!(!fixture.started.load(Ordering::SeqCst));
    assert!(owner.diagnostics().latest().is_none());
    let quiet = wakes.load(Ordering::SeqCst);
    settle();
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        quiet,
        "Busy self-woke the worker"
    );
    fixture.drain.release();
    // Nothing is submitted after the release; the other identity must reach
    // activation from the worker's own scheduling.
    eventually("cleanup completion stranded activation", || {
        fixture.started.load(Ordering::SeqCst)
    });
    assert!(owner.diagnostics().latest().is_none());
    assert!(matches!(
        wait(catalog.operation(stop, command)),
        Ok(OperationState::Completed(OperationResult::Paused { .. }))
    ));
    fixture.held.lock().unwrap().take();
    wait(owner.close()).unwrap();
}
