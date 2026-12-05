//! [`Sensor`], a test driver with one file-backed service.
use prns_identities::owned::{CatalogKeyLease, Driver};
use prns_identities_core::{
    DependencyReport, EffectTicket, IdentityGuard, IdentityRecord, IdentityReference,
    InitializedService, KeyReference, LocalIdentityId, ServiceDependency, ServiceFailure,
    ServiceId, ServiceSet,
};
use prns_identities_runtime as rt;
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{atomic::AtomicBool, atomic::Ordering, Arc, Mutex},
    task::{Context, Poll, Waker},
};

/// A switch a test flips to let a pending driver step finish.
#[derive(Default)]
pub struct Gate {
    pub open: AtomicBool,
    pub wake: Mutex<Option<Waker>>,
}
impl Gate {
    pub fn release(&self) {
        self.open.store(true, Ordering::SeqCst);
        let wake = self.wake.lock().unwrap().take();
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}
pub struct PendingEffect {
    scope: rt::Scope,
    gate: Arc<Gate>,
    _key: CatalogKeyLease,
}
impl Future for PendingEffect {
    type Output = rt::Evidence<()>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut wake = self.gate.wake.lock().unwrap();
        if self.gate.open.load(Ordering::SeqCst) {
            Poll::Ready(rt::Evidence {
                scope: self.scope,
                value: (),
            })
        } else {
            *wake = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}
pub const SENSOR: ServiceId = ServiceId(421);

/// A driver with one service, [`SENSOR`], that records each identity in a file
/// under `root`. Activation holds a key until `activation` is released, and
/// draining waits for `drain`.
pub struct Sensor {
    pub root: PathBuf,
    pub wake: Waker,
    pub activation: Arc<Gate>,
    pub drain: Arc<Gate>,
    pub started: Arc<AtomicBool>,
    pub fail_drain: Arc<AtomicBool>,
    pub panic_activation: bool,
    pub keys: Vec<(rt::OwnerToken, CatalogKeyLease)>,
    pub effect: Option<Pin<Box<PendingEffect>>>,
    pub held: Arc<Mutex<Option<CatalogKeyLease>>>,
}
impl Sensor {
    fn record(&self, id: LocalIdentityId) -> PathBuf {
        self.root.join(format!("sensor-{}", id.sequence))
    }
    pub fn dependency() -> ServiceDependency {
        ServiceDependency {
            service: SENSOR,
            revision: 1,
            pending_messages: 0,
            unsettled_control: 0,
            authority_count: 0,
            recovery_pending: false,
            quiescence_supported: true,
        }
    }
}
impl Driver<4> for Sensor {
    fn activation_plan(
        &self,
        record: &IdentityRecord<4>,
    ) -> Result<rt::ActivationPlan<4>, rt::Fault> {
        let mut plans = Vec::new();
        for service in record.services.iter() {
            if service != SENSOR {
                return Err(rt::Fault::UnsupportedService);
            }
            plans.push(rt::ServicePlan {
                service,
                resources: rt::Resources::ZERO,
                requires_receive_state: true,
                capabilities: rt::Capabilities::QUALIFIED,
            });
        }
        rt::ActivationPlan::new(
            rt::Resources {
                held_keys: 1,
                ..rt::Resources::ZERO
            },
            &plans,
        )
    }
    fn dependencies(
        &mut self,
        _: IdentityReference,
        services: ServiceSet<4>,
    ) -> Result<DependencyReport<4>, rt::Fault> {
        let mut entries = Vec::new();
        for service in services.iter() {
            if service != SENSOR {
                return Err(rt::Fault::UnsupportedService);
            }
            entries.push(Self::dependency());
        }
        DependencyReport::new(&entries, 0).map_err(rt::Fault::Authority)
    }
    fn bind_key(&mut self, owner: rt::OwnerToken, key: CatalogKeyLease) {
        self.keys.push((owner, key));
    }
    fn classify_failure(&self, _: &rt::Fault) -> ServiceFailure {
        ServiceFailure::StorageUnavailable
    }
}
impl rt::configuration::ServiceInitializer for Sensor {
    type Error = rt::Fault;
    fn initialize_service(
        &mut self,
        ticket: EffectTicket,
        identity: IdentityGuard,
        _: KeyReference,
        service: ServiceId,
    ) -> Result<InitializedService, Self::Error> {
        if service != SENSOR {
            return Err(rt::Fault::UnsupportedService);
        }
        let expected = *identity.public_hash.as_bytes();
        let path = self.record(identity.id);
        match std::fs::read(&path) {
            Ok(bytes) if bytes == expected => {}
            Ok(_) => return Err(rt::Fault::WrongIdentity),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|_| rt::Fault::StorageNotReady)?;
                file.write_all(&expected)
                    .map_err(|_| rt::Fault::StorageNotReady)?;
                file.sync_all().map_err(|_| rt::Fault::StorageNotReady)?;
                std::fs::File::open(&self.root).unwrap().sync_all().unwrap();
            }
            Err(_) => return Err(rt::Fault::StorageNotReady),
        }
        Ok(InitializedService { ticket, service })
    }
}
impl rt::ScopedDriver<4> for Sensor {
    type Error = rt::Fault;
    fn preflight(
        &mut self,
        scope: rt::Scope,
        plan: &rt::ActivationPlan<4>,
    ) -> Result<rt::Progress<rt::Evidence<rt::Resources>>, Self::Error> {
        Ok(rt::Progress::Complete(rt::Evidence {
            scope,
            value: plan.total()?,
        }))
    }
    fn prepare_service(
        &mut self,
        scope: rt::Scope,
        _: KeyReference,
        _: rt::ServicePlan,
    ) -> Result<rt::Progress<rt::Evidence<rt::PreparedService>>, Self::Error> {
        if std::fs::read(self.record(scope.identity.id)).map_err(|_| rt::Fault::StorageNotReady)?
            != *scope.identity.public_hash.as_bytes()
        {
            return Err(rt::Fault::WrongIdentity);
        }
        Ok(rt::Progress::Complete(rt::Evidence {
            scope,
            value: rt::PreparedService {
                storage_ready: true,
                receive_state_restored: true,
            },
        }))
    }
    fn activate_service(
        &mut self,
        scope: rt::Scope,
        _: rt::ServicePlan,
    ) -> Result<rt::Progress<rt::Evidence<()>>, Self::Error> {
        if self.effect.is_none() {
            let key = self
                .keys
                .iter()
                .find(|(owner, _)| *owner == scope.owner)
                .unwrap()
                .1
                .clone();
            *self.held.lock().unwrap() = Some(key.clone());
            self.effect = Some(Box::pin(PendingEffect {
                scope,
                gate: self.activation.clone(),
                _key: key,
            }));
            self.started.store(true, Ordering::SeqCst);
            assert!(
                !self.panic_activation,
                "injected driver panic after retaining a key"
            );
        }
        match self
            .effect
            .as_mut()
            .unwrap()
            .as_mut()
            .poll(&mut Context::from_waker(&self.wake))
        {
            Poll::Pending => Ok(rt::Progress::Pending),
            Poll::Ready(evidence) => {
                self.effect = None;
                Ok(rt::Progress::Complete(evidence))
            }
        }
    }
    fn fence_previous_workers(
        &mut self,
        scope: rt::Scope,
    ) -> Result<rt::Progress<rt::Evidence<bool>>, Self::Error> {
        if let Some(effect) = self
            .effect
            .as_mut()
            .filter(|effect| effect.scope.owner == scope.owner)
        {
            if effect
                .as_mut()
                .poll(&mut Context::from_waker(&self.wake))
                .is_pending()
            {
                return Ok(rt::Progress::Pending);
            }
            self.effect = None;
        }
        Ok(rt::Progress::Complete(rt::Evidence { scope, value: true }))
    }
    fn quiesce_service(
        &mut self,
        scope: rt::Scope,
        _: rt::ServicePlan,
    ) -> Result<rt::Progress<rt::Evidence<rt::QuiescedService>>, Self::Error> {
        let mut wake = self.drain.wake.lock().unwrap();
        *wake = Some(self.wake.clone());
        if self.fail_drain.load(Ordering::SeqCst) {
            return Err(rt::Fault::StorageNotReady);
        }
        if !self.drain.open.load(Ordering::SeqCst) {
            *wake = Some(self.wake.clone());
            return Ok(rt::Progress::Pending);
        }
        Ok(rt::Progress::Complete(rt::Evidence {
            scope,
            value: rt::QuiescedService {
                evidence: rt::QuiescenceEvidence::COMPLETE,
                dependencies: Self::dependency(),
            },
        }))
    }
    fn release_identity(
        &mut self,
        scope: rt::Scope,
    ) -> Result<rt::Progress<rt::Evidence<rt::ReleasedIdentity<4>>>, Self::Error> {
        self.keys.retain(|(owner, _)| *owner != scope.owner);
        let services = if self.record(scope.identity.id).exists() {
            ServiceSet::new(&[SENSOR]).unwrap()
        } else {
            ServiceSet::empty()
        };
        let report = self.dependencies(
            IdentityReference {
                id: scope.identity.id,
                public_hash: scope.identity.public_hash,
            },
            services,
        )?;
        Ok(rt::Progress::Complete(rt::Evidence {
            scope,
            value: rt::ReleasedIdentity {
                owned_reservations_released: true,
                shared_owners_preserved: true,
                report,
            },
        }))
    }
}

/// The shared state of a [`Sensor`]. Tests keep it to drive and observe the
/// sensor the owner built.
#[derive(Clone)]
pub struct SensorFixture {
    pub root: PathBuf,
    pub activation: Arc<Gate>,
    pub drain: Arc<Gate>,
    pub started: Arc<AtomicBool>,
    pub fail_drain: Arc<AtomicBool>,
    pub panic_activation: bool,
    pub held: Arc<Mutex<Option<CatalogKeyLease>>>,
}
impl SensorFixture {
    /// A fixture recording under `root`, with both gates closed.
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            activation: Arc::new(Gate::default()),
            drain: Arc::new(Gate::default()),
            started: Arc::new(AtomicBool::new(false)),
            fail_drain: Arc::new(AtomicBool::new(false)),
            panic_activation: false,
            held: Arc::new(Mutex::new(None)),
        }
    }
    pub fn sensor(&self, wake: Waker) -> Sensor {
        Sensor {
            root: self.root.clone(),
            wake,
            activation: self.activation.clone(),
            drain: self.drain.clone(),
            started: self.started.clone(),
            fail_drain: self.fail_drain.clone(),
            panic_activation: self.panic_activation,
            keys: Vec::new(),
            effect: None,
            held: self.held.clone(),
        }
    }
    /// An owner factory that builds a sensor sharing this fixture's state.
    pub fn factory(&self) -> impl FnOnce(Waker) -> Result<Sensor, rt::Fault> + Send + 'static {
        let fixture = self.clone();
        move |wake| Ok(fixture.sensor(wake))
    }
}
