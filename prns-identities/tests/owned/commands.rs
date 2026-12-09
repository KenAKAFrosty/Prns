//! Driver commands submitted with [`Commands`] and run with [`Admission`] on
//! a worker the test starts itself, using [`run`].
use crate::sensor::{Gate, Sensor, SensorFixture, SENSOR};
use crate::support::{admit, begin, completed, create, options, wait, Only, Root};
use prns_identities::api::{CommandDigest, IdentityCatalogClient};
use prns_identities::owned::{
    run, Access, Admission, AdmissionError, CatalogKeyLease, CommandHandler, Commands,
    DiagnosticObserver, Driver, Error, IdentityOnly, OwnerJob, Permit, RecoveryAdmission,
};
use prns_identities::IdentityStore;
use prns_identities_core::{
    ApiError, DependencyReport, EffectTicket, Fault, IdentityGuard, IdentityRecord,
    IdentityReference, InitializedService, KeyReference, ServiceFailure, ServiceId, ServiceSet,
    SubmissionFailure, TransitionTarget,
};
use prns_identities_runtime as rt;
use std::sync::{atomic::Ordering, Arc};
use std::task::Context;
use std::time::Duration;

#[derive(Debug)]
enum SensorError {
    Admission(AdmissionError),
    Io,
    Conflict,
    Closed,
}
struct Measurement {
    id: [u8; 16],
    value: u8,
}
enum SensorJob {
    Block {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    },
    Measure {
        identity: IdentityReference,
        measurement: Measurement,
        reply: std::sync::mpsc::Sender<Result<u8, SensorError>>,
    },
    DeferMeasure {
        identity: IdentityReference,
        measurement: Measurement,
        ready: Arc<Gate>,
        entered: std::sync::mpsc::Sender<()>,
    },
    Read {
        identity: IdentityReference,
        reply: std::sync::mpsc::Sender<Result<Vec<u8>, SensorError>>,
    },
    Label {
        identity: IdentityReference,
        reply: std::sync::mpsc::Sender<Result<(), SensorError>>,
    },
}
struct PendingMeasurement {
    identity: IdentityReference,
    measurement: Measurement,
    ready: Arc<Gate>,
    permit: Option<Permit>,
}
struct BorrowedSensor<'a> {
    sensor: Sensor,
    log: &'a mut std::fs::File,
    pending: Option<PendingMeasurement>,
    network: Option<rt::NetworkPermit>,
}
impl BorrowedSensor<'_> {
    fn measurements(&mut self) -> Result<Vec<u8>, SensorError> {
        use std::io::{Read, Seek};
        self.log.rewind().map_err(|_| SensorError::Io)?;
        let mut bytes = Vec::new();
        self.log
            .read_to_end(&mut bytes)
            .map_err(|_| SensorError::Io)?;
        if bytes.len() % 17 != 0 {
            return Err(SensorError::Io);
        }
        Ok(bytes)
    }
    fn measure(
        &mut self,
        identity: IdentityReference,
        measurement: Measurement,
        admission: &mut dyn Admission,
    ) -> Result<u8, SensorError> {
        // Look for an earlier write of this measurement before admitting a
        // new one.
        let recovery = admission
            .acquire(identity, Access::Recovery)
            .map_err(SensorError::Admission)?;
        let rows = self.measurements();
        admission
            .settle(recovery, rt::Settlement::Committed)
            .map_err(SensorError::Admission)?;
        let rows = rows?;
        if let Some(row) = rows
            .as_chunks::<17>()
            .0
            .iter()
            .find(|row| row[..16] == measurement.id)
        {
            return if row[16] == measurement.value {
                Ok(row[16])
            } else {
                Err(SensorError::Conflict)
            };
        }
        let permit = admission
            .acquire(
                identity,
                Access::ServiceMutation {
                    service: SENSOR,
                    operation: rt::MutationId(measurement.id),
                },
            )
            .map_err(SensorError::Admission)?;
        let result = (|| {
            use std::io::{Seek, Write};
            self.log
                .seek(std::io::SeekFrom::End(0))
                .map_err(|_| SensorError::Io)?;
            self.log
                .write_all(&measurement.id)
                .map_err(|_| SensorError::Io)?;
            self.log
                .write_all(&[measurement.value])
                .map_err(|_| SensorError::Io)?;
            self.log.sync_all().map_err(|_| SensorError::Io)?;
            Ok(measurement.value)
        })();
        // A successful synced write is final. After an I/O error the outcome
        // is unknown, so the permit stays unsettled.
        if result.is_ok() {
            admission
                .settle(permit, rt::Settlement::Committed)
                .map_err(SensorError::Admission)?;
        }
        result
    }
}
impl CommandHandler<4, SensorJob> for BorrowedSensor<'_> {
    fn command(&mut self, job: SensorJob, admission: &mut dyn Admission) {
        match job {
            SensorJob::Block { entered, release } => {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            SensorJob::Measure {
                identity,
                measurement,
                reply,
            } => {
                let _ = reply.send(self.measure(identity, measurement, admission));
            }
            SensorJob::DeferMeasure {
                identity,
                measurement,
                ready,
                entered,
            } => {
                use std::io::{Seek, Write};
                assert!(self.pending.is_none());
                let network = self.network.unwrap();
                assert_eq!(network.admission().identity.id, identity.id);
                admission.validate_network(network).unwrap();
                let permit = admission
                    .acquire_network(network, rt::MutationId(measurement.id))
                    .unwrap();
                self.pending = Some(PendingMeasurement {
                    identity,
                    measurement,
                    ready,
                    permit: Some(permit),
                });
                // The driver keeps the permit after the command returns.
                // `poll_recovery` settles it only after reading the row back;
                // releasing the gate alone is not evidence.
                let pending = self.pending.as_ref().unwrap();
                self.log.seek(std::io::SeekFrom::End(0)).unwrap();
                self.log.write_all(&pending.measurement.id).unwrap();
                self.log.write_all(&[pending.measurement.value]).unwrap();
                self.log.sync_all().unwrap();
                entered.send(()).unwrap();
            }
            SensorJob::Read { identity, reply } => {
                let result = (|| {
                    let permit = admission
                        .acquire(identity, Access::History)
                        .map_err(SensorError::Admission)?;
                    let result = self.measurements();
                    admission
                        .settle(permit, rt::Settlement::Committed)
                        .map_err(SensorError::Admission)?;
                    result
                })();
                let _ = reply.send(result);
            }
            SensorJob::Label { identity, reply } => {
                let result = (|| {
                    let permit = admission
                        .acquire(identity, Access::LocalMutation)
                        .map_err(SensorError::Admission)?;
                    std::fs::write(self.sensor.root.join("private-label"), b"sensor")
                        .map_err(|_| SensorError::Io)?;
                    admission
                        .settle(permit, rt::Settlement::Committed)
                        .map_err(SensorError::Admission)
                })();
                let _ = reply.send(result);
            }
        }
    }
    fn reject(job: SensorJob) {
        match job {
            SensorJob::Block { .. } | SensorJob::DeferMeasure { .. } => {}
            SensorJob::Measure { reply, .. } => {
                let _ = reply.send(Err(SensorError::Closed));
            }
            SensorJob::Read { reply, .. } => {
                let _ = reply.send(Err(SensorError::Closed));
            }
            SensorJob::Label { reply, .. } => {
                let _ = reply.send(Err(SensorError::Closed));
            }
        }
    }
}
// Lifecycle steps delegate to the wrapped sensor.
impl Driver<4> for BorrowedSensor<'_> {
    fn dispatch_opened(&mut self, permit: rt::NetworkPermit) {
        assert_eq!(permit.service(), SENSOR);
        assert!(self
            .sensor
            .keys
            .iter()
            .any(|(owner, _)| *owner == permit.owner()));
        self.network = Some(permit);
    }
    fn poll_recovery(&mut self, context: &mut Context<'_>, admission: &mut dyn RecoveryAdmission) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        {
            let mut wake = pending.ready.wake.lock().unwrap();
            if !pending.ready.open.load(Ordering::SeqCst) {
                *wake = Some(context.waker().clone());
                return;
            }
        }
        admission
            .validate_existing(
                pending.identity,
                SENSOR,
                rt::MutationId(pending.measurement.id),
                pending.permit.as_ref().unwrap(),
            )
            .unwrap();
        let id = pending.measurement.id;
        let value = pending.measurement.value;
        let rows = self.measurements().unwrap();
        assert!(rows
            .as_chunks::<17>()
            .0
            .iter()
            .any(|row| row[..16] == id && row[16] == value));
        admission
            .settle_existing(
                &mut self.pending.as_mut().unwrap().permit,
                rt::Settlement::Committed,
            )
            .unwrap();
        assert!(self.pending.as_ref().unwrap().permit.is_none());
        self.pending = None;
    }
    fn activation_plan(
        &self,
        record: &IdentityRecord<4>,
    ) -> Result<rt::ActivationPlan<4>, rt::Fault> {
        self.sensor.activation_plan(record)
    }
    fn dependencies(
        &mut self,
        identity: IdentityReference,
        services: ServiceSet<4>,
    ) -> Result<DependencyReport<4>, rt::Fault> {
        self.sensor.dependencies(identity, services)
    }
    fn bind_key(&mut self, owner: rt::OwnerToken, key: CatalogKeyLease) {
        self.sensor.bind_key(owner, key);
    }
    fn classify_failure(&self, error: &rt::Fault) -> ServiceFailure {
        self.sensor.classify_failure(error)
    }
}
impl rt::configuration::ServiceInitializer for BorrowedSensor<'_> {
    type Error = rt::Fault;
    fn initialize_service(
        &mut self,
        ticket: EffectTicket,
        identity: IdentityGuard,
        key: KeyReference,
        service: ServiceId,
    ) -> Result<InitializedService, Self::Error> {
        self.sensor
            .initialize_service(ticket, identity, key, service)
    }
}
impl rt::ScopedDriver<4> for BorrowedSensor<'_> {
    type Error = rt::Fault;
    fn preflight(
        &mut self,
        scope: rt::Scope,
        plan: &rt::ActivationPlan<4>,
    ) -> Result<rt::Progress<rt::Evidence<rt::Resources>>, Self::Error> {
        self.sensor.preflight(scope, plan)
    }
    fn prepare_service(
        &mut self,
        scope: rt::Scope,
        key: KeyReference,
        plan: rt::ServicePlan,
    ) -> Result<rt::Progress<rt::Evidence<rt::PreparedService>>, Self::Error> {
        self.sensor.prepare_service(scope, key, plan)
    }
    fn activate_service(
        &mut self,
        scope: rt::Scope,
        plan: rt::ServicePlan,
    ) -> Result<rt::Progress<rt::Evidence<()>>, Self::Error> {
        self.sensor.activate_service(scope, plan)
    }
    fn fence_previous_workers(
        &mut self,
        scope: rt::Scope,
    ) -> Result<rt::Progress<rt::Evidence<bool>>, Self::Error> {
        self.sensor.fence_previous_workers(scope)
    }
    fn quiesce_service(
        &mut self,
        scope: rt::Scope,
        plan: rt::ServicePlan,
    ) -> Result<rt::Progress<rt::Evidence<rt::QuiescedService>>, Self::Error> {
        self.sensor.quiesce_service(scope, plan)
    }
    fn release_identity(
        &mut self,
        scope: rt::Scope,
    ) -> Result<rt::Progress<rt::Evidence<rt::ReleasedIdentity<4>>>, Self::Error> {
        self.sensor.release_identity(scope)
    }
}
fn measurement(
    commands: &Commands<SensorJob>,
    identity: IdentityReference,
    id: u8,
    value: u8,
) -> Result<u8, SensorError> {
    let (reply, result) = std::sync::mpsc::channel();
    commands
        .submit(SensorJob::Measure {
            identity,
            measurement: Measurement {
                id: [id; 16],
                value,
            },
            reply,
        })
        .unwrap();
    result.recv_timeout(Duration::from_secs(5)).unwrap()
}
fn borrowed_sensor_worker(
    root: &Root,
    fixture: &SensorFixture,
) -> prns_storage::Worker<OwnerJob<SensorJob>, Error<rt::Fault>> {
    prns_storage::Worker::start("borrowed-sensor", options().queue_capacity, {
        let root = root.0.clone();
        let fixture = fixture.clone();
        move |inbox: prns_storage::Inbox<OwnerJob<SensorJob>>| {
            let mut store = IdentityStore::<4, 32, 4>::create_new(root)?;
            let mut log = std::fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(fixture.root.join("measurements"))
                .map_err(prns_identities::Error::Io)?;
            run::<4, 32, 4, 16, _, SensorJob>(
                inbox,
                &mut store,
                options(),
                DiagnosticObserver::default(),
                |wake| {
                    Ok(BorrowedSensor {
                        sensor: fixture.sensor(wake),
                        log: &mut log,
                        pending: None,
                        network: None,
                    })
                },
            )
        }
    })
    .unwrap()
}

/// A sensor fixture for a borrowed worker, with both gates open.
fn open_fixture(domain: &Root) -> SensorFixture {
    let fixture = SensorFixture::new(domain.0.clone());
    fixture.activation.release();
    fixture.drain.release();
    fixture
}

#[test]
fn borrowed_native_command_lane_recovers_before_fresh_admission_and_keeps_storage_after_pause() {
    let root = Root::new();
    let domain = Root::new();
    std::fs::create_dir(&domain.0).unwrap();
    let fixture = open_fixture(&domain);
    let worker = borrowed_sensor_worker(&root, &fixture);
    let client = IdentityCatalogClient::from_lane(worker.client(), worker.control_client(), 32, 4);
    let commands = Commands::from_lane(worker.client());
    let identity = create(&client, 1, ServiceSet::empty());
    let (add, prepared) = begin(&client, &identity, TransitionTarget::AddService(SENSOR));
    completed(&client, add, prepared.clone());
    let (enable, prepared) = begin(&client, &identity, TransitionTarget::Enable);
    completed(&client, enable, prepared.clone());
    fixture.held.lock().unwrap().take();
    assert_eq!(
        measurement(&commands, identity.reference(), 1, 19).unwrap(),
        19
    );
    let prepared = wait(identity.prepare(TransitionTarget::Pause)).unwrap();
    let pause = wait(client.reserve(prepared.clone(), CommandDigest([11; 32]))).unwrap();
    let (entered, entry) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    commands
        .submit(SensorJob::Block {
            entered,
            release: released,
        })
        .unwrap();
    entry.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut queued = Vec::new();
    for id in 10..18 {
        let (reply, result) = std::sync::mpsc::channel();
        commands
            .submit(SensorJob::Measure {
                identity: identity.reference(),
                measurement: Measurement {
                    id: [id; 16],
                    value: id,
                },
                reply,
            })
            .unwrap();
        queued.push(result);
    }
    assert_eq!(
        wait(client.identities()),
        Err(ApiError::Submission {
            reason: SubmissionFailure::Full
        })
    );
    // Only stopping transitions may use the control queue.
    let stopping = admit(identity.begin(pause, prepared.clone()));
    assert_eq!(
        wait(identity.prepare(TransitionTarget::Pause)),
        Err(ApiError::Submission {
            reason: SubmissionFailure::Full
        })
    );
    release.send(()).unwrap();
    wait(stopping).unwrap();
    // Each queued measurement runs either while the pause drains (Busy) or
    // after it finished (Paused). Both refuse it.
    for result in queued {
        assert!(matches!(
            result.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(SensorError::Admission(AdmissionError::Authority(
                Fault::Busy | Fault::Paused
            )))
        ));
    }
    completed(&client, pause, prepared.clone());
    assert_eq!(
        measurement(&commands, identity.reference(), 1, 19).unwrap(),
        19
    );
    assert!(matches!(
        measurement(&commands, identity.reference(), 1, 20),
        Err(SensorError::Conflict)
    ));
    assert!(matches!(
        measurement(&commands, identity.reference(), 2, 25),
        Err(SensorError::Admission(AdmissionError::Authority(
            Fault::Paused
        )))
    ));
    let (reply, result) = std::sync::mpsc::channel();
    commands
        .submit(SensorJob::Label {
            identity: identity.reference(),
            reply,
        })
        .unwrap();
    result
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read(domain.0.join("private-label")).unwrap(),
        b"sensor"
    );
    let (retire, prepared) = begin(&client, &identity, TransitionTarget::Retire);
    completed(&client, retire, prepared.clone());
    let (reply, result) = std::sync::mpsc::channel();
    commands
        .submit(SensorJob::Read {
            identity: identity.reference(),
            reply,
        })
        .unwrap();
    assert_eq!(
        result
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .len(),
        17
    );
    let (reply, result) = std::sync::mpsc::channel();
    commands
        .submit(SensorJob::Label {
            identity: identity.reference(),
            reply,
        })
        .unwrap();
    assert!(matches!(
        result.recv_timeout(Duration::from_secs(5)).unwrap(),
        Err(SensorError::Admission(AdmissionError::Authority(
            Fault::Retired
        )))
    ));
    worker.request_close();
    wait(worker.closed()).unwrap();
}

#[test]
fn retained_original_mutation_recovers_without_client_jobs_during_close() {
    let root = Root::new();
    let domain = Root::new();
    std::fs::create_dir(&domain.0).unwrap();
    let fixture = open_fixture(&domain);
    let worker = borrowed_sensor_worker(&root, &fixture);
    let client = IdentityCatalogClient::from_lane(worker.client(), worker.control_client(), 32, 4);
    let identity = create(&client, 1, ServiceSet::empty());
    let (add, prepared) = begin(&client, &identity, TransitionTarget::AddService(SENSOR));
    completed(&client, add, prepared.clone());
    let (enable, prepared) = begin(&client, &identity, TransitionTarget::Enable);
    completed(&client, enable, prepared.clone());
    fixture.held.lock().unwrap().take();
    let before = wait(identity.snapshot()).unwrap().identity;
    let ready = Arc::new(Gate::default());
    let (entered, observed) = std::sync::mpsc::channel();
    Commands::from_lane(worker.client())
        .submit(SensorJob::DeferMeasure {
            identity: identity.reference(),
            measurement: Measurement {
                id: [31; 16],
                value: 72,
            },
            ready: ready.clone(),
            entered,
        })
        .unwrap();
    observed.recv_timeout(Duration::from_secs(5)).unwrap();
    let completion = worker.closed();
    worker.request_close();
    drop(worker);
    drop(client);
    assert!(completion.status().is_none());
    assert!(matches!(
        Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)),
        Err(Error::Store(prns_identities::Error::Busy))
    ));
    // The queue is closed, so only the driver's own wake can finish the
    // pending measurement.
    ready.release();
    wait(completion).unwrap();
    let rows = std::fs::read(domain.0.join("measurements")).unwrap();
    assert_eq!(rows.len(), 17);
    assert_eq!(&rows[..16], &[31; 16]);
    assert_eq!(rows[16], 72);
    let owner = Only::open_existing(&root.0, options(), |_| Ok(IdentityOnly)).unwrap();
    assert_eq!(
        wait(
            owner
                .client()
                .identity(before.reference())
                .unwrap()
                .snapshot()
        )
        .unwrap()
        .identity,
        before
    );
    wait(owner.close()).unwrap();
}
