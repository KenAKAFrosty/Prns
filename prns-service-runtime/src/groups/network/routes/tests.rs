#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn request(data: &[u8], destination: DestinationHash) -> PrnsEvent<'_> {
    PrnsEvent::Message(prns_runtime::runtime::Message::Request {
        destination: prns_runtime::wire::DestinationHash::new(destination.into_bytes()),
        link_id: prns_runtime::routing::links::LinkId::new([2; 16]),
        request_id: prns_runtime::routing::links::request::RequestId([3; 16]),
        requester: Some(prns_runtime::identity::IdentityHash::new([4; 16])),
        path_hash: prns_runtime::routing::request_handlers::RequestPathHash::of(
            transport::REQUEST_PATH,
        ),
        requested_at: prns_runtime::engine::InstantMillis(0),
        rtt: prns_runtime::units::RttMillis::new(7),
        data,
    })
}

#[test]
fn install_takes_the_application_events_and_keeps_an_existing_callback() {
    let router = Router::new().unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let mut embedding = HostEmbedding {
        on_event: Some(Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        })),
        ..HostEmbedding::default()
    };
    router.install(&mut embedding);
    assert_eq!(
        embedding.application_events,
        ApplicationEventDispatch::EmbeddingCallback
    );
    let destination = DestinationHash::new([5; 16]);
    let mut callback = embedding.on_event.take().unwrap();
    callback(request(&[0xc4, 1, 9], destination));
    assert_eq!(seen.load(Ordering::SeqCst), 1);

    // A second install keeps the first chain, which still reaches the caller.
    embedding.on_event = Some(callback);
    router.install(&mut embedding);
    (embedding.on_event.as_mut().unwrap())(request(&[0xc4, 1, 9], destination));
    assert_eq!(seen.load(Ordering::SeqCst), 2);
}

#[test]
fn install_without_a_callback_still_routes_events() {
    let router = Router::new().unwrap();
    let mut embedding = HostEmbedding::default();
    router.install(&mut embedding);
    assert_eq!(
        embedding.application_events,
        ApplicationEventDispatch::EmbeddingCallback
    );
    (embedding.on_event.as_mut().unwrap())(request(&[0xc4, 1, 9], DestinationHash::new([5; 16])));
}

/// Routes of a real identity owner and host.
#[cfg(unix)]
mod owned_routes {
    use super::*;
    use crate::groups::network::{CarrierLimits, NetworkContext};
    use prns_host_runtime::owner::OwnedSession;
    use prns_host_runtime::service_scope::HostServiceScopeError;
    use prns_identities::api::{Command, CreateKey, CreateRequestId};
    use prns_identities::owned;
    use prns_identities_core as identity;
    use prns_identities_runtime as runtime;
    use std::{
        num::NonZeroUsize,
        pin::pin,
        task::{Context, Poll, Waker},
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc::error::TryRecvError;

    #[derive(Default)]
    struct Captured {
        dispatch: Mutex<Option<DispatchLease>>,
        key: Mutex<Option<CatalogKeyLease>>,
    }

    /// An identity-only driver that keeps the leases it is given.
    struct Capture(Arc<Captured>);
    impl owned::Driver<1> for Capture {
        fn bind_dispatch(&mut self, _: runtime::OwnerToken, lease: DispatchLease) {
            *self.0.dispatch.lock().unwrap() = Some(lease);
        }
        fn bind_key(&mut self, _: runtime::OwnerToken, key: CatalogKeyLease) {
            *self.0.key.lock().unwrap() = Some(key);
        }
        fn activation_plan(
            &self,
            record: &identity::IdentityRecord<1>,
        ) -> Result<runtime::ActivationPlan<1>, runtime::Fault> {
            <owned::IdentityOnly as owned::Driver<1>>::activation_plan(&owned::IdentityOnly, record)
        }
        fn dependencies(
            &mut self,
            identity: identity::IdentityReference,
            services: identity::ServiceSet<1>,
        ) -> Result<identity::DependencyReport<1>, runtime::Fault> {
            <owned::IdentityOnly as owned::Driver<1>>::dependencies(
                &mut owned::IdentityOnly,
                identity,
                services,
            )
        }
        fn classify_failure(&self, _: &runtime::Fault) -> identity::ServiceFailure {
            identity::ServiceFailure::StorageUnavailable
        }
    }
    impl runtime::configuration::ServiceInitializer for Capture {
        type Error = runtime::Fault;
        fn initialize_service(
            &mut self,
            _: identity::EffectTicket,
            _: identity::IdentityGuard,
            _: identity::KeyReference,
            _: identity::ServiceId,
        ) -> Result<identity::InitializedService, Self::Error> {
            Err(runtime::Fault::UnsupportedService)
        }
    }
    impl runtime::ScopedDriver<1> for Capture {
        type Error = runtime::Fault;
        fn preflight(
            &mut self,
            scope: runtime::Scope,
            plan: &runtime::ActivationPlan<1>,
        ) -> Result<runtime::Progress<runtime::Evidence<runtime::Resources>>, Self::Error> {
            <owned::IdentityOnly as runtime::ScopedDriver<1>>::preflight(
                &mut owned::IdentityOnly,
                scope,
                plan,
            )
        }
        fn prepare_service(
            &mut self,
            scope: runtime::Scope,
            key: identity::KeyReference,
            plan: runtime::ServicePlan,
        ) -> Result<runtime::Progress<runtime::Evidence<runtime::PreparedService>>, Self::Error>
        {
            <owned::IdentityOnly as runtime::ScopedDriver<1>>::prepare_service(
                &mut owned::IdentityOnly,
                scope,
                key,
                plan,
            )
        }
        fn activate_service(
            &mut self,
            scope: runtime::Scope,
            plan: runtime::ServicePlan,
        ) -> Result<runtime::Progress<runtime::Evidence<()>>, Self::Error> {
            <owned::IdentityOnly as runtime::ScopedDriver<1>>::activate_service(
                &mut owned::IdentityOnly,
                scope,
                plan,
            )
        }
        fn fence_previous_workers(
            &mut self,
            scope: runtime::Scope,
        ) -> Result<runtime::Progress<runtime::Evidence<bool>>, Self::Error> {
            <owned::IdentityOnly as runtime::ScopedDriver<1>>::fence_previous_workers(
                &mut owned::IdentityOnly,
                scope,
            )
        }
        fn quiesce_service(
            &mut self,
            scope: runtime::Scope,
            plan: runtime::ServicePlan,
        ) -> Result<runtime::Progress<runtime::Evidence<runtime::QuiescedService>>, Self::Error>
        {
            <owned::IdentityOnly as runtime::ScopedDriver<1>>::quiesce_service(
                &mut owned::IdentityOnly,
                scope,
                plan,
            )
        }
        fn release_identity(
            &mut self,
            scope: runtime::Scope,
        ) -> Result<runtime::Progress<runtime::Evidence<runtime::ReleasedIdentity<1>>>, Self::Error>
        {
            <owned::IdentityOnly as runtime::ScopedDriver<1>>::release_identity(
                &mut owned::IdentityOnly,
                scope,
            )
        }
    }

    type Owner = owned::Owner<1, 8, 1, 4, Capture>;

    fn owner_options() -> owned::Options {
        owned::Options {
            queue_capacity: NonZeroUsize::new(4).unwrap(),
            budget: runtime::Budget {
                capacity: runtime::Resources {
                    held_keys: 1,
                    ..runtime::Resources::ZERO
                },
                infrastructure_reserve: runtime::Resources::ZERO,
            },
        }
    }

    /// One ingress job per queue, so the queue's bound is visible.
    fn limits() -> CarrierLimits {
        CarrierLimits {
            operations: 2,
            outgoing_links: 1,
            sync: transport::Limits {
                max_frame_bytes: 134,
                max_page_items: 1,
                max_peers: 2,
                inbound_jobs: 1,
                exchange_timeout: Duration::from_secs(3),
            },
            enrollment: transport::enrollment::Limits {
                max_frame_bytes: 134,
                inbound_jobs: 1,
                exchange_timeout: Duration::from_secs(3),
            },
        }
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

    fn capture(
        captured: &Arc<Captured>,
    ) -> impl FnOnce(std::task::Waker) -> Result<Capture, runtime::Fault> + Send + 'static {
        let captured = captured.clone();
        move |_| Ok(Capture(captured))
    }

    fn pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> bool {
        matches!(
            future.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        )
    }

    async fn enable(owner: &Owner) {
        let client = owner.client();
        let scope = client.creation_scope().await.unwrap();
        let created = client
            .create_or_recover(
                CreateRequestId {
                    scope,
                    nonce: [1; 32],
                },
                CreateKey::Generate,
                identity::Metadata::new("router", None).unwrap(),
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(
            created.result,
            identity::OperationResult::Created { .. }
        ));
        let record = client.identities().await.unwrap().remove(0);
        let selected = client.identity(record.reference()).unwrap();
        let prepared = selected
            .prepare(identity::TransitionTarget::Enable)
            .await
            .unwrap();
        let token = client
            .reserve(prepared.clone(), identity::CommandDigest([2; 32]))
            .await
            .unwrap();
        selected.begin(token, prepared.clone()).await.unwrap();
        // The catalog has no completion notification; poll with a deadline.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = client
                .operation(token, Command::Transition(prepared.clone()))
                .await
                .unwrap();
            if let identity::OperationState::Completed(result) = state {
                assert!(matches!(result, identity::OperationResult::Enabled { .. }));
                return;
            }
            assert!(Instant::now() < deadline, "the identity did not enable");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[test]
    fn bounded_ingress_fences_at_close_and_the_route_keeps_the_key_until_finished() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("catalog");
        let captured = Arc::new(Captured::default());
        let owner = Owner::create_new(&path, owner_options(), capture(&captured)).unwrap();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = executor.handle().clone();
        executor.block_on(async {
            enable(&owner).await;
            let router = Router::new().unwrap();
            let mut embedding = HostEmbedding::default();
            router.install(&mut embedding);

            // A host that queues application events cannot feed the routes.
            let queue_host = OwnedSession::open(config()).await.unwrap();
            assert!(matches!(
                NetworkContext::attach(queue_host.client(), handle.clone(), router.clone()),
                Err(NetworkAttachError::ApplicationEventsUnavailable)
            ));
            queue_host.stop().await.unwrap();

            let host = OwnedSession::open_with_embedding(config(), embedding)
                .await
                .unwrap();
            assert!(matches!(
                host.client()
                    .events()
                    .claim_stream(prns_host::ConsumerLane::ApplicationEvents),
                Err(prns_host::ConsumerUnavailable {
                    lane: prns_host::ConsumerLane::ApplicationEvents
                })
            ));
            // A scoped client cannot carry the group endpoints.
            assert!(matches!(
                NetworkContext::attach(
                    host.client_scope().client(),
                    handle.clone(),
                    router.clone()
                ),
                Err(NetworkAttachError::Host(
                    prns_host_runtime::owner::SessionError::RestrictedCapability
                ))
            ));
            let context = NetworkContext::attach(host.client(), handle, router.clone()).unwrap();
            let dispatch = captured.dispatch.lock().unwrap().take().unwrap();
            let key = captured.key.lock().unwrap().take().unwrap();
            let mut prepared = context
                .prepare(dispatch.clone(), key.clone(), limits())
                .unwrap();
            assert!(matches!(
                context.prepare(dispatch.clone(), key, limits()),
                Err(NetworkAttachError::DuplicateIdentity)
            ));

            let destination = prepared.registration.sync_destination();
            router.on_event_ref(&request(&[0xc4, 3, 9, 8, 7], destination));
            router.on_event_ref(&request(&[0xc4, 3, 6, 5, 4], destination));
            assert_eq!(prepared.sync_jobs.try_recv().unwrap().data(), [9, 8, 7]);
            assert!(matches!(
                prepared.sync_jobs.try_recv(),
                Err(TryRecvError::Empty)
            ));
            let link = prns_host::LinkId::new([8; 16]);
            prepared
                .registration
                .scope()
                .reserve_link()
                .unwrap()
                .track(link);

            // Closing the owner closes dispatch at once, before it drains.
            let completion = owner.close();
            let mut completion = pin!(completion);
            assert!(!dispatch.is_open());
            assert!(pending(completion.as_mut()));
            router.on_event_ref(&request(&[0xc4, 1, 9], destination));
            assert!(matches!(
                prepared.sync_jobs.try_recv(),
                Err(TryRecvError::Empty)
            ));
            // The route's key keeps the catalog locked.
            assert!(matches!(
                Owner::open_existing(&path, owner_options(), capture(&captured)),
                Err(owned::Error::Store(prns_identities::Error::Busy))
            ));
            // A scope that still admits operations has not drained.
            assert!(matches!(
                prepared.registration.finish(),
                Err(NetworkAttachError::Scope(HostServiceScopeError::NotDrained))
            ));
            prepared.registration.scope().fence();
            router.on_event_ref(&PrnsEvent::Diagnostic(
                prns_runtime::runtime::Diagnostic::LinkClosed {
                    link_id: prns_runtime::routing::links::LinkId::new(link.into_bytes()),
                    reason: prns_runtime::engine::LinkClosedReason::LocallyClosed,
                },
            ));
            // This fixture registered no endpoints, so only the tracked link
            // and the route need releasing.
            prepared.registration.finish().unwrap();
            prepared.registration.finish().unwrap();
            assert!(pending(completion.as_mut()));
            drop(prepared);
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), completion).await,
                Ok(Ok(()))
            ));
            drop(context);
            host.stop().await.unwrap();
        });
    }
}
