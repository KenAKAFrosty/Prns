#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::announcements::{self, Announcements};
use super::*;
use crate::groups::network::Router;
use crate::groups::GroupLimits;
use crate::stores::StoreOptions;
use crate::worker::{Observers, ServiceWorker, WorkerOptions};
use crate::OpenMode;
use prns_host_runtime::{owner::OwnedSession, HostEmbedding};
use prns_identities::announces::{
    Configuration, InterfaceAvailability, Interval, Jitter, ManualRequest,
};
use prns_identities::api::{
    Command, CreateKey, CreateRequestId, IdentityCatalogClient, IdentityClient, ImportKey,
};
use std::{future::Future, num::NonZeroUsize, path::Path, time::Instant};

const WAIT: Duration = Duration::from_secs(10);

fn executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(WAIT, future)
        .await
        .expect("the wait timed out")
}

fn carrier() -> CarrierLimits {
    CarrierLimits {
        operations: 4,
        outgoing_links: 1,
        sync: transport::Limits {
            max_frame_bytes: 131_072,
            max_page_items: 8,
            max_peers: 4,
            inbound_jobs: 2,
            exchange_timeout: Duration::from_secs(1),
        },
        enrollment: transport::enrollment::Limits {
            max_frame_bytes: 131_072,
            inbound_jobs: 2,
            exchange_timeout: Duration::from_secs(1),
        },
    }
}

fn options() -> WorkerOptions {
    let driver = DriverOptions {
        carrier: carrier(),
        policy: groups::SyncPolicy::default(),
        announce_interval: Interval::Manual,
    }
    .validate()
    .unwrap();
    WorkerOptions {
        identities: owned::Options {
            queue_capacity: NonZeroUsize::new(16).unwrap(),
            budget: runtime::Budget {
                capacity: runtime::Resources {
                    held_keys: 2,
                    destinations: 4,
                    request_handlers: 4,
                    links: 2,
                    queue_slots: 32,
                },
                infrastructure_reserve: runtime::Resources::ZERO,
            },
        },
        stores: StoreOptions {
            per_identity: prns_storage::database::Options {
                cache_bytes: 1 << 20,
            },
            total_cache_bytes: MAX_IDENTITIES << 20,
        }
        .validate()
        .unwrap(),
        groups: GroupLimits {
            retention: groups::retained::Limits {
                max_operations: 16,
                max_bytes: 1 << 20,
                ..Default::default()
            },
            catalog: groups::enrollment::CatalogLimits::default(),
            validation_cache_entries: NonZeroUsize::new(4).unwrap(),
            #[cfg(feature = "archive")]
            archive: crate::GroupArchive::Off,
            profile_support: driver.profile_support().unwrap(),
        }
        .validate()
        .unwrap(),
        client: groups::ClientLimits::default(),
        driver,
    }
}

fn open(path: &Path, mode: OpenMode, observers: Observers) -> ServiceWorker {
    match ServiceWorker::open(path.to_owned(), mode, options(), observers) {
        Ok(worker) => worker,
        Err(_) => panic!("the storage worker did not open"),
    }
}

async fn close(worker: ServiceWorker) {
    assert!(matches!(within(worker.close()).await, Ok(())));
}

fn config() -> prns_host::HostConfig {
    prns_host::HostConfig {
        identity: prns_host::IdentityConfig::GenerateEphemeral,
        persistence: prns_host::PersistenceConfig::Ephemeral,
        role: prns_host::HostRole::Endpoint,
        destinations: vec![],
        required_capabilities: vec![],
        limits: prns_host::PrnsLimits::balanced(),
    }
}

/// A host whose application events reach `router`.
async fn host() -> (Arc<OwnedSession>, Router) {
    let router = Router::new().unwrap();
    let mut embedding = HostEmbedding::default();
    router.install(&mut embedding);
    let host = OwnedSession::open_with_embedding(config(), embedding)
        .await
        .unwrap();
    (host, router)
}

async fn submit(
    worker: &ServiceWorker,
    command: impl FnOnce(super::super::command::Reply) -> ServiceCommand,
) -> Result<(), GroupDriverError> {
    let (reply, result) = oneshot::channel();
    worker.commands().submit(command(reply)).unwrap();
    within(result).await.unwrap()
}

async fn attach(worker: &ServiceWorker, host: &OwnedSession, router: Router) -> NetworkContext {
    let context =
        NetworkContext::attach(host.client(), tokio::runtime::Handle::current(), router).unwrap();
    let attached = context.clone();
    submit(worker, move |reply| ServiceCommand::Attach(attached, reply))
        .await
        .unwrap();
    context
}

/// Run `check` on the storage worker, against the driver's own state.
async fn inspect<T: Send + 'static>(
    worker: &ServiceWorker,
    check: impl FnOnce(&mut GroupDriver) -> T + Send + 'static,
) -> T {
    let (reply, result) = oneshot::channel();
    worker
        .commands()
        .submit(ServiceCommand::Inspect(Box::new(move |driver| {
            let _ = reply.send(check(driver));
        })))
        .unwrap();
    within(result)
        .await
        .expect("the check failed on the storage worker")
}

fn secret(key: u8) -> IdentitySecretKey {
    IdentitySecretKey::new([key; 64])
}

async fn create(client: &IdentityCatalogClient, key: u8, name: Option<&str>) -> IdentityClient {
    let scope = client.creation_scope().await.unwrap();
    let created = client
        .create_or_recover(
            CreateRequestId {
                scope,
                nonce: [key; 32],
            },
            CreateKey::Import {
                key: Arc::new(ImportKey::from(secret(key))),
            },
            core::Metadata::new("private label", name).unwrap(),
            vec![],
        )
        .await
        .unwrap();
    let core::OperationResult::Created { identity } = created.result else {
        panic!("not created: {:?}", created.result);
    };
    let record = client
        .identities()
        .await
        .unwrap()
        .into_iter()
        .find(|record| record.id == identity)
        .unwrap();
    client.identity(record.reference()).unwrap()
}

/// The catalog has no completion notification, so this polls with a deadline.
async fn transition(
    client: &IdentityCatalogClient,
    identity: &IdentityClient,
    target: core::TransitionTarget,
) -> core::OperationResult {
    within(async {
        let prepared = identity.prepare(target).await.unwrap();
        let token = client
            .reserve(prepared.clone(), core::CommandDigest([5; 32]))
            .await
            .unwrap();
        identity.begin(token, prepared.clone()).await.unwrap();
        loop {
            let state = client
                .operation(token, Command::Transition(prepared.clone()))
                .await
                .unwrap();
            if let core::OperationState::Completed(result) = state {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
}

async fn configured(client: &IdentityCatalogClient, key: u8, name: Option<&str>) -> IdentityClient {
    let identity = create(client, key, name).await;
    assert!(matches!(
        transition(
            client,
            &identity,
            core::TransitionTarget::AddService(GROUP_SERVICE)
        )
        .await,
        core::OperationResult::ServiceAdded {
            service: GROUP_SERVICE,
            ..
        }
    ));
    identity
}

fn registration(
    key: u8,
    enrollment: bool,
) -> prns_host_runtime::service_registration::ServiceRegistration {
    let config = if enrollment {
        transport::enrollment::destination_config(carrier().enrollment).unwrap()
    } else {
        transport::destination_config(carrier().sync).unwrap()
    };
    staged_service_registration(config, secret(key)).unwrap()
}

fn endpoint(host: &OwnedSession) -> ServiceEndpoint {
    host.client()
        .service_client()
        .unwrap()
        .protocols()
        .service_endpoint()
}

async fn retire(endpoint: &ServiceEndpoint) {
    let pause = endpoint.prepare_pause(vec![]).await.unwrap();
    // The host has no drain notification.
    within(async {
        while !pause.is_drained() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    endpoint.finish_pause(&pause).await.unwrap();
}

/// The identity's sync endpoint is registered when registering it again
/// conflicts. Registration finishes after the activation, so this retries.
async fn assert_registered(host: &OwnedSession, key: u8) {
    let probe = endpoint(host);
    let deadline = Instant::now() + WAIT;
    loop {
        match probe.register(registration(key, false)).await {
            Err(ServiceLifecycleError::Conflict) => return,
            Ok(_) => panic!("the sync endpoint was not registered"),
            Err(error) => {
                assert!(Instant::now() < deadline, "registration probe: {error:?}");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }
}

/// Wait until the group runner of `identity` serves its endpoints. Runner
/// state has no notification.
#[cfg(feature = "contact-card")]
async fn running(worker: &ServiceWorker, identity: core::IdentityReference) {
    let client = local::client(worker.submission(), identity);
    within(async {
        while client
            .synchronization_progress(prns_groups_core::GroupId([0; 32]))
            .runner
            != groups::RunnerState::Running
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
}

#[test]
fn closing_retires_both_endpoints_and_reopening_keeps_the_identity() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("runtime");
        let (host, router) = host().await;
        let worker = open(&path, OpenMode::CreateNew, Observers::default());
        let context = attach(&worker, &host, router.clone()).await;
        let client = worker.identities();
        let identity = configured(&client, 41, None).await;
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::Enabled { .. }
        ));
        assert_registered(&host, 41).await;
        let before = identity.snapshot().await.unwrap().identity;
        let groups = local::client(worker.submission(), identity.reference());
        assert_eq!(
            groups.identity().await.unwrap().as_bytes(),
            identity.reference().public_hash.as_bytes()
        );
        close(worker).await;
        assert!(matches!(
            groups.identity().await,
            Err(groups::ApiError::Unavailable)
        ));

        // Both endpoints retired before the catalog unlocked.
        for enrollment in [false, true] {
            let probe = endpoint(&host);
            probe.register(registration(41, enrollment)).await.unwrap();
            retire(&probe).await;
        }
        // The same router takes the identity's route again.
        let worker = open(&path, OpenMode::OpenExisting, Observers::default());
        attach(&worker, &host, router).await;
        let identity = worker.identities().identity(identity.reference()).unwrap();
        let reopened = identity.snapshot().await.unwrap();
        assert_eq!(reopened.identity, before);
        assert_eq!(reopened.runtime, core::RuntimeStatus::Unavailable);
        identity.recover().await.unwrap();
        within(async {
            while identity.snapshot().await.unwrap().runtime != core::RuntimeStatus::Running {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
        assert_registered(&host, 41).await;
        close(worker).await;
        assert!(context.diagnostics().latest().is_none());
        host.stop().await.unwrap();
    });
}

#[test]
fn a_partial_registration_retires_its_first_endpoint_and_keeps_the_foreign_one() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("runtime");
        let (host, router) = host().await;
        let foreign = endpoint(&host);
        foreign.register(registration(43, true)).await.unwrap();
        let worker = open(&path, OpenMode::CreateNew, Observers::default());
        let context = attach(&worker, &host, router.clone()).await;
        let client = worker.identities();
        let identity = configured(&client, 43, None).await;
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::ActivationFailed { .. }
        ));
        let failure = context.diagnostics().latest().unwrap();
        assert_eq!(failure.effect, Effect::Registration);
        assert!(matches!(
            failure.error.as_ref(),
            EffectFailure::Service(ServiceLifecycleError::Conflict)
        ));
        close(worker).await;

        // The foreign endpoint is untouched and the sync endpoint is free.
        foreign.activate_ingress().await.unwrap();
        let sync = endpoint(&host);
        sync.register(registration(43, false)).await.unwrap();
        retire(&sync).await;
        retire(&foreign).await;

        // The router is clean, so a new worker can activate the identity.
        let worker = open(&path, OpenMode::OpenExisting, Observers::default());
        attach(&worker, &host, router).await;
        let client = worker.identities();
        let identity = client.identity(identity.reference()).unwrap();
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::Enabled { .. }
        ));
        close(worker).await;
        host.stop().await.unwrap();
    });
}

#[test]
fn one_host_attaches_at_a_time_and_detaching_waits_for_active_identities() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let (host, router) = host().await;
        let worker = open(
            &root.path().join("runtime"),
            OpenMode::CreateNew,
            Observers::default(),
        );
        let context = attach(&worker, &host, router).await;
        assert!(matches!(
            submit(&worker, |reply| ServiceCommand::Attach(
                context.clone(),
                reply
            ))
            .await,
            Err(GroupDriverError::AlreadyAttached)
        ));
        let client = worker.identities();
        let identity = configured(&client, 45, None).await;
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::Enabled { .. }
        ));
        assert!(matches!(
            submit(&worker, ServiceCommand::Detach).await,
            Err(GroupDriverError::Network(NetworkAttachError::NotDrained))
        ));
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Pause).await,
            core::OperationResult::Paused { .. }
        ));
        assert!(matches!(
            submit(&worker, ServiceCommand::Detach).await,
            Ok(())
        ));
        // Without a host the identity cannot activate.
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::ActivationFailed { .. }
        ));
        close(worker).await;
        host.stop().await.unwrap();
    });
}

#[test]
fn a_cancelled_effect_reports_its_owner_and_keeps_its_first_result() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let (host, router) = host().await;
        let worker = open(
            &root.path().join("runtime"),
            OpenMode::CreateNew,
            Observers::default(),
        );
        let context = attach(&worker, &host, router).await;
        let client = worker.identities();
        let identity = configured(&client, 47, None).await;
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::Enabled { .. }
        ));
        let reference = identity.reference();
        let (owner, mut task) = inspect(&worker, move |driver| {
            let context = driver.network.clone().unwrap();
            let owner = driver
                .owners
                .iter()
                .find(|entry| entry.identity == Some(reference))
                .unwrap()
                .owner;
            let task = Task::spawn(
                &context,
                owner,
                Effect::Retirement,
                std::future::pending::<Result<(), EffectFailure>>(),
            );
            task.completion_probe().unwrap().abort();
            (owner, task)
        })
        .await;
        let result = within(std::future::poll_fn(|cx| match task.poll(cx.waker()) {
            Some(result) => std::task::Poll::Ready(result),
            None => std::task::Poll::Pending,
        }))
        .await;
        assert!(matches!(
            result.as_ref().map_err(Arc::as_ref),
            Err(EffectFailure::TaskCancelled)
        ));
        let failure = context.diagnostics().latest().unwrap();
        assert_eq!(failure.owner, owner);
        assert_eq!(failure.effect, Effect::Retirement);
        assert!(matches!(
            failure.error.as_ref(),
            EffectFailure::TaskCancelled
        ));
        // Polling again returns the first result and starts nothing.
        assert!(matches!(
            task.poll(Waker::noop()),
            Some(Err(error)) if matches!(*error, EffectFailure::TaskCancelled)
        ));
        assert!(task.completion_probe().is_none());
        close(worker).await;
        host.stop().await.unwrap();
    });
}

#[test]
fn an_announce_failure_is_cleared_when_a_host_attaches() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let observers = Observers::default();
        observers
            .announcements
            .record(core::ApiError::WorkerStopped);
        let worker = open(
            &root.path().join("runtime"),
            OpenMode::CreateNew,
            observers.clone(),
        );
        assert_eq!(
            observers.announcements.latest(),
            Some(core::ApiError::WorkerStopped)
        );
        let (host, router) = host().await;
        attach(&worker, &host, router).await;
        assert_eq!(observers.announcements.latest(), None);
        close(worker).await;
        host.stop().await.unwrap();
    });
}

#[test]
fn an_announce_that_goes_out_clears_the_latest_failure() {
    let root = tempfile::tempdir().unwrap();
    let health = AnnouncementHealth::default();
    let mut announcements = Announcements::open(root.path(), health.clone()).unwrap();
    let identity = core::IdentityReference {
        id: core::LocalIdentityId {
            incarnation: [7; 16],
            sequence: 1,
        },
        public_hash: core::IdentityHash::new([8; 16]),
    };
    let key = announcements::key(identity);
    let now = announcements.now();
    announcements
        .scheduler
        .configure(
            key,
            Configuration {
                channels: 0b11,
                interval: Interval::Manual,
                enabled: true,
            },
            now,
            None,
        )
        .unwrap();
    assert_eq!(
        announcements
            .scheduler
            .request_manual(key, now, None)
            .unwrap(),
        ManualRequest::Queued
    );
    let due = announcements.scheduler.next_ready_at(now).unwrap().unwrap();
    let reservation = announcements
        .scheduler
        .reserve_next_matching(
            due,
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0),
            |_| true,
        )
        .unwrap()
        .unwrap();
    health.record(core::ApiError::WorkerStopped);
    announcements.complete(reservation, 0b01).unwrap();
    assert_eq!(health.latest(), None);
}

/// A contact card that is being updated delays the identity's announce. The
/// manual request and the schedule stay as they were.
#[cfg(feature = "contact-card")]
fn check_contact_refresh_keeps_manual_intent(driver: &mut GroupDriver) {
    use super::announcements::{online, payload_ready};
    let index = driver
        .owners
        .iter()
        .position(online)
        .expect("an online identity");
    let identity = driver.owners[index].identity.unwrap();
    let installed = driver.owners[index].contact.installed.take();
    assert!(online(&driver.owners[index]));
    assert!(!payload_ready(&driver.owners[index]));
    assert!(matches!(
        driver.announce_request(identity, announces::AnnounceRequest::Manual),
        Ok(announces::AnnounceReply::Manual(
            ManualRequest::Queued | ManualRequest::Throttled { .. }
        ))
    ));
    driver
        .poll_announcements_inner(&mut TaskContext::from_waker(Waker::noop()))
        .unwrap();
    let key = announcements::key(identity);
    let pending = driver.announcements.scheduler.snapshot();
    assert!(
        pending
            .entries
            .iter()
            .flatten()
            .find(|entry| entry.key == key)
            .unwrap()
            .configuration
            .enabled
    );
    let sequence = pending.last_sequence;
    let now = driver.announcements.now();
    let due = driver
        .announcements
        .scheduler
        .next_ready_at(now)
        .unwrap()
        .expect("the manual request stays queued");
    let ready = |owners: &[Resources], key: announces::AnnounceKey| {
        owners.iter().any(|entry| {
            payload_ready(entry) && entry.identity.is_some_and(|value| value.id == key.identity)
        })
    };
    let owners = &driver.owners;
    assert!(driver
        .announcements
        .scheduler
        .reserve_next_matching(
            due,
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0),
            |key| ready(owners, key),
        )
        .unwrap()
        .is_none());
    assert_eq!(
        driver.announcements.scheduler.snapshot().last_sequence,
        sequence
    );

    driver.owners[index].contact.installed = installed;
    assert!(payload_ready(&driver.owners[index]));
    let owners = &driver.owners;
    let reservation = driver
        .announcements
        .scheduler
        .reserve_next_matching(
            due,
            None,
            InterfaceAvailability::Eligible,
            Jitter::new(0),
            |key| ready(owners, key),
        )
        .unwrap()
        .expect("the same request is eligible once the card is current");
    driver.announcements.complete(reservation, 0).unwrap();

    // A name that is valid identity metadata but that the card format cannot
    // carry gives an empty card. The identity stays online.
    let name = driver.owners[index].contact.name;
    driver.owners[index].contact.name = Some(contact::CardName::Shown(
        core::PublishedName::new("old\u{202e}name").unwrap(),
    ));
    assert_eq!(
        contact::card(&driver.owners[index]).unwrap(),
        Vec::<u8>::new()
    );
    assert!(online(&driver.owners[index]));
    driver.owners[index].contact.name = name;
}

#[cfg(feature = "contact-card")]
#[test]
fn a_contact_card_update_delays_a_manual_announce_without_dropping_it() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let (host, router) = host().await;
        let worker = open(
            &root.path().join("runtime"),
            OpenMode::CreateNew,
            Observers::default(),
        );
        attach(&worker, &host, router).await;
        let client = worker.identities();
        let identity = configured(&client, 51, Some("Alice")).await;
        assert!(matches!(
            transition(&client, &identity, core::TransitionTarget::Enable).await,
            core::OperationResult::Enabled { .. }
        ));
        running(&worker, identity.reference()).await;
        let reference = identity.reference();
        let name = inspect(&worker, move |driver| {
            let entry = driver
                .owners
                .iter()
                .find(|entry| entry.identity == Some(reference))
                .unwrap();
            (entry.contact.name, entry.contact.installed)
        })
        .await;
        let alice = Some(contact::CardName::Shown(
            core::PublishedName::new("Alice").unwrap(),
        ));
        assert_eq!(name, (alice, alice));
        inspect(&worker, check_contact_refresh_keeps_manual_intent).await;
        close(worker).await;
        host.stop().await.unwrap();
    });
}
