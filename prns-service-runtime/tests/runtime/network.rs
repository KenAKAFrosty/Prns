//! Two runtimes, each starting its own host, reach each other over a
//! controlled wire. Every frame still crosses a real node, path discovery,
//! an authenticated link and the group carrier.

use crate::support::{
    self, assert_matches,
    journey::{binary, create, execute, invite, lifecycle, members, now, publish, record},
    start, wire, GROUP_SERVICE, QUERY_PAGE, WAIT,
};
use prns_groups::{enrollment::InvitationState, Clock, GroupLifecycle, Intent, SystemClock};
use prns_host_runtime::{HostEmbedding, HostPreparedAttachment};
use prns_identities::api::{IdentityCatalogClient, IdentityClient};
use prns_identities_core as core;
use prns_service_runtime::{
    GroupArchive, NetworkStatus, Networking, OpenMode, RuntimeOptions, ServiceRuntime,
};
use std::{path::Path, sync::atomic::Ordering, time::Duration};
use tokio::sync::mpsc;

fn options() -> RuntimeOptions {
    RuntimeOptions {
        archive: GroupArchive::Keep(prns_groups::archive::Limits {
            max_records: 256,
            max_bytes: 8 << 20,
        }),
        ..support::options()
    }
}

/// A host start that attaches one end of the wire.
fn embedding(interface: wire::ControlledInterface) -> HostEmbedding {
    HostEmbedding {
        prepare_interfaces: Some(Box::new(move |client| {
            Ok(vec![HostPreparedAttachment::Interface {
                attachment: client.protocols().attach(interface),
                kind: prns_host::InterfaceKind::Pipe,
            }])
        })),
        ..HostEmbedding::default()
    }
}

/// How long a new invitation may take to reach its recipient. A group runner
/// lists enrollment work at a sweep, 60 s apart, or when a commit wakes it, so
/// this bound shows that a commit through the application's group client wakes
/// the identity's runner.
const PROMPT: Duration = Duration::from_secs(5);

async fn within<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(WAIT, future)
        .await
        .expect("the wait timed out")
}

async fn open(path: &Path, mode: OpenMode, embedding: HostEmbedding) -> ServiceRuntime {
    let runtime =
        ServiceRuntime::open(path, mode, Networking::Start(start(embedding)), options()).unwrap();
    within(runtime.ready()).await.unwrap();
    within(runtime.network_ready()).await.unwrap();
    runtime
}

async fn close(runtime: &ServiceRuntime) {
    assert_matches!(within(runtime.close().wait()).await, Ok(()));
    assert_matches!(runtime.status().network, NetworkStatus::Offline);
}

fn executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Sign, encode and verify a contact card the way a peer receives it, and
/// return the identity a peer invites.
async fn card(identity: &IdentityClient, name: &str) -> prns_host::IdentityHash {
    let bytes = identity
        .contact_card(
            prns_groups_reticulum::contact_card::enrollment_service_name_hash(),
            name.into(),
        )
        .await
        .unwrap();
    let mut uri = [0; prns_contact_card::MAX_URI_BYTES];
    let length = prns_contact_card::encode_uri(&bytes, &mut uri).unwrap();
    let mut decoded = [0; prns_contact_card::MAX_CARD_BYTES];
    let length =
        prns_contact_card::decode_uri(std::str::from_utf8(&uri[..length]).unwrap(), &mut decoded)
            .unwrap();
    let verified = prns_contact_card::verify(&decoded[..length]).unwrap();
    let recipient = prns_groups_reticulum::contact_card::enrollment_recipient(&verified).unwrap();
    assert_eq!(
        recipient.as_bytes(),
        identity.reference().public_hash.as_bytes()
    );
    assert_eq!(verified.display_name().as_str(), name);
    assert_eq!(
        verified.destination_hash(),
        prns_groups_reticulum::enrollment_destination_for(recipient)
            .unwrap()
            .as_bytes()
    );
    recipient
}

async fn enable(catalog: &IdentityCatalogClient, identity: &IdentityClient) {
    assert_matches!(
        support::transition(catalog, identity, core::TransitionTarget::Enable).await,
        core::OperationResult::Enabled { .. }
    );
}

/// The identity stores in a runtime's directory.
fn stores(path: &Path) -> usize {
    std::fs::read_dir(path.join("domains"))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_file())
        .count()
}

/// Announce both group destinations of `identity` from its own host, so the
/// peer learns their paths. Scheduled announces skip the wire's loopback
/// interfaces.
async fn introduce(runtime: &ServiceRuntime, identity: &IdentityClient) {
    let host = runtime.host().unwrap();
    let hash = prns_host::IdentityHash::new(*identity.reference().public_hash.as_bytes());
    for destination in [
        prns_groups_reticulum::destination_for(hash).unwrap(),
        prns_groups_reticulum::enrollment_destination_for(hash).unwrap(),
    ] {
        within(async {
            loop {
                let sent = host
                    .execute(prns_host::HostCommand::Announce {
                        destination,
                        interface: None,
                    })
                    .await;
                match sent {
                    Ok(Ok(_)) => return,
                    // Publishing the contact card replaced the registration
                    // while this announce was being signed.
                    Ok(Err(prns_host::CommandFailure::WriteFailed { detail }))
                        if detail == "Rejected(NotRegistered)" =>
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    other => panic!("{other:?}"),
                }
            }
        })
        .await;
    }
}

/// Announce `destination` until the observer accepts a card that `wanted`
/// takes, and return it. The runtime publishes the contact card after the
/// identity runs and reports nothing when it is done, so this retries with a
/// deadline. A host accepts one announce per destination each second.
async fn announced(
    host: &prns_host_runtime::owner::HostClient,
    destination: prns_host::DestinationHash,
    cards: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    wanted: impl Fn(&prns_contact_card::VerifiedContactCard<'_>) -> bool,
) -> Vec<u8> {
    within(async {
        loop {
            let sent = host
                .execute(prns_host::HostCommand::Announce {
                    destination,
                    interface: None,
                })
                .await;
            match sent {
                Ok(Ok(_)) => {
                    let received =
                        tokio::time::timeout(Duration::from_millis(1100), cards.recv()).await;
                    if let Ok(Some(card)) = received {
                        if wanted(&prns_contact_card::verify(&card).unwrap()) {
                            return card;
                        }
                    }
                }
                // Publishing the card replaced the registration while this
                // announce was being signed.
                Ok(Err(prns_host::CommandFailure::WriteFailed { detail }))
                    if detail == "Rejected(NotRegistered)" =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => panic!("{other:?}"),
            }
        }
    })
    .await
}

#[test]
fn two_runtimes_invite_deliver_and_recover_over_their_own_hosts() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        // The third end of the wire is the host Bob starts after reopening.
        let (interfaces, wire, forwarding) = wire::prepare::<3>();
        wire.set_online(2, false);
        let mut interfaces = interfaces.into_iter();
        let paths = [root.path().join("alice"), root.path().join("bob")];
        let mut runtimes = Vec::new();
        for path in &paths {
            let interface = interfaces.next().unwrap();
            runtimes.push(open(path, OpenMode::CreateNew, embedding(interface)).await);
        }
        let reopen = interfaces.next().unwrap();
        let forwarder = tokio::spawn(forwarding);

        let mut identities = Vec::new();
        let mut recipients = Vec::new();
        for (index, name) in ["Alice", "Bob"].into_iter().enumerate() {
            let catalog = runtimes[index].identities().unwrap();
            let identity = support::create(&catalog, index as u8 + 1, Some(name)).await;
            // Signing a card adds no service and makes no group store.
            recipients.push(card(&identity, name).await);
            assert!(identity
                .snapshot()
                .await
                .unwrap()
                .identity
                .services
                .is_empty());
            assert_eq!(stores(&paths[index]), 0);
            assert_matches!(
                support::transition(
                    &catalog,
                    &identity,
                    core::TransitionTarget::AddService(GROUP_SERVICE)
                )
                .await,
                core::OperationResult::ServiceAdded {
                    service: GROUP_SERVICE,
                    ..
                }
            );
            enable(&catalog, &identity).await;
            support::running(&identity).await;
            introduce(&runtimes[index], &identity).await;
            identities.push(identity);
        }
        let mut clients: Vec<_> = runtimes
            .iter()
            .zip(&identities)
            .map(|(runtime, identity)| runtime.groups(identity.reference()).unwrap())
            .collect();
        for client in &clients {
            let page = client.conversations(None, QUERY_PAGE).await.unwrap();
            assert!(page.items.is_empty() && page.next.is_none());
        }

        let (group_a, group_b) = tokio::join!(
            create(&clients[0], "Alice initiated"),
            create(&clients[1], "Bob initiated")
        );
        assert_ne!(group_a, group_b);
        let (offer_a, offer_b) = tokio::join!(
            invite(&clients[0], group_a, recipients[1]),
            invite(&clients[1], group_b, recipients[0])
        );
        for (recipient, offer) in [(&clients[1], offer_a), (&clients[0], offer_b)] {
            tokio::time::timeout(PROMPT, async {
                loop {
                    let page = recipient
                        .invitations(now(), None, QUERY_PAGE)
                        .await
                        .unwrap();
                    assert!(page.next.is_none());
                    if page
                        .items
                        .iter()
                        .any(|item| item.id == offer && item.state == InvitationState::Pending)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the invitation reaches its recipient promptly");
            // An invitation is no membership until it is accepted.
            let page = recipient.conversations(None, QUERY_PAGE).await.unwrap();
            assert_eq!((page.items.len(), page.next.is_none()), (1, true));
        }
        tokio::join!(
            execute(
                &clients[1],
                Intent::Respond {
                    invitation: offer_a,
                    accept: true
                }
            ),
            execute(
                &clients[0],
                Intent::Respond {
                    invitation: offer_b,
                    accept: true
                }
            )
        );
        tokio::join!(
            members(&clients[0], group_a),
            members(&clients[1], group_a),
            members(&clients[0], group_b),
            members(&clients[1], group_b)
        );
        let payload = binary(group_a, 2048);
        let expected = payload.body.clone();
        let first = publish(&clients[0], payload).await;
        let second = publish(&clients[1], binary(group_b, 128)).await;
        let received = record(&clients[1], group_a, first, false).await;
        assert_eq!(received.record.body.as_slice(), expected.as_slice());
        assert_eq!(received.author_identity, recipients[0]);
        tokio::join!(
            record(&clients[0], group_a, first, true),
            record(&clients[0], group_b, second, false),
            record(&clients[1], group_b, second, true)
        );

        // A paused identity keeps its local history. Reopening keeps the
        // pause; nothing activates until a client enables it again.
        let reference = identities[1].reference();
        let catalog = runtimes[1].identities().unwrap();
        assert_matches!(
            support::transition(&catalog, &identities[1], core::TransitionTarget::Pause).await,
            core::OperationResult::Paused { .. }
        );
        assert_eq!(
            clients[1]
                .records(group_a, None, 100, SystemClock.now())
                .await
                .unwrap()
                .records
                .len(),
            1
        );
        let offline = publish(&clients[0], binary(group_a, 1024)).await;
        assert_eq!(
            record(&clients[0], group_a, offline, false)
                .await
                .progress
                .summary
                .pending,
            1
        );
        let bob = runtimes.pop().unwrap();
        close(&bob).await;
        drop(bob);
        assert_matches!(
            clients[1].identity().await,
            Err(prns_groups::ApiError::Unavailable)
        );
        wire.set_online(1, false);
        wire.set_online(2, true);
        let bob = open(&paths[1], OpenMode::OpenExisting, embedding(reopen)).await;
        let catalog = bob.identities().unwrap();
        identities[1] = catalog.identity(reference).unwrap();
        let snapshot = identities[1].snapshot().await.unwrap();
        assert_eq!(snapshot.identity.desired, core::DesiredState::Paused);
        assert_eq!(snapshot.runtime, core::RuntimeStatus::Unavailable);
        clients[1] = bob.groups(reference).unwrap();
        enable(&catalog, &identities[1]).await;
        runtimes.push(bob);
        tokio::join!(
            record(&clients[1], group_a, offline, false),
            record(&clients[0], group_a, offline, true)
        );
        execute(&clients[0], Intent::Close { group: group_a }).await;
        lifecycle(&clients[1], group_a, GroupLifecycle::Closed).await;
        execute(&clients[1], Intent::Close { group: group_b }).await;
        lifecycle(&clients[0], group_b, GroupLifecycle::Closed).await;
        for runtime in &runtimes {
            close(runtime).await;
        }
        drop(runtimes);

        // History stays readable and deletable with no host at all.
        for (index, path) in paths.iter().enumerate() {
            let runtime =
                ServiceRuntime::open(path, OpenMode::OpenExisting, Networking::Offline, options())
                    .unwrap();
            within(runtime.ready()).await.unwrap();
            let identity = runtime
                .identities()
                .unwrap()
                .identity(identities[index].reference())
                .unwrap();
            assert_eq!(
                identity.snapshot().await.unwrap().runtime,
                core::RuntimeStatus::Unavailable
            );
            let client = runtime.groups(identity.reference()).unwrap();
            assert_eq!(
                client
                    .records(group_a, None, 100, SystemClock.now())
                    .await
                    .unwrap()
                    .records
                    .len(),
                2
            );
            for group in [group_a, group_b] {
                execute(&client, Intent::DeleteLocal { group }).await;
            }
            let page = client.conversations(None, QUERY_PAGE).await.unwrap();
            assert!(page.items.is_empty() && page.next.is_none());
            close(&runtime).await;
        }
        // The records crossed the wire as resources, with their proofs.
        assert!(wire.resources.load(Ordering::SeqCst) > 0);
        assert!(wire.resource_proofs.load(Ordering::SeqCst) > 0);
        forwarder.abort();
    });
}

#[test]
fn the_enrollment_announce_carries_the_committed_published_name() {
    executor().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let (interfaces, wire, forwarding) = wire::prepare::<2>();
        let mut interfaces = interfaces.into_iter();
        let advertiser = open(
            &root.path().join("advertiser"),
            OpenMode::CreateNew,
            embedding(interfaces.next().unwrap()),
        )
        .await;
        let (observed, mut cards) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut observing = embedding(interfaces.next().unwrap());
        observing.accepted_announces = Some(Box::new(move |announce| {
            if !announce.app_data.is_empty() {
                let _ = observed.send(announce.app_data.to_vec());
            }
        }));
        let observer = open(
            &root.path().join("observer"),
            OpenMode::CreateNew,
            observing,
        )
        .await;
        let forwarder = tokio::spawn(forwarding);

        let catalog = advertiser.identities().unwrap();
        let identity = support::create(&catalog, 9, None).await;
        let before = identity.snapshot().await.unwrap().identity;
        let guard = identity
            .update_metadata(
                before.metadata_guard(),
                core::Metadata::new("private local label", Some("Public Alice")).unwrap(),
            )
            .await
            .unwrap();
        assert_matches!(
            support::transition(
                &catalog,
                &identity,
                core::TransitionTarget::AddService(GROUP_SERVICE)
            )
            .await,
            core::OperationResult::ServiceAdded {
                service: GROUP_SERVICE,
                ..
            }
        );
        enable(&catalog, &identity).await;
        support::running(&identity).await;

        let recipient = prns_host::IdentityHash::new(*identity.reference().public_hash.as_bytes());
        let destination = prns_groups_reticulum::enrollment_destination_for(recipient).unwrap();
        let host = advertiser.host().unwrap();
        let first = announced(&host, destination, &mut cards, |card| {
            card.display_name().as_str() == "Public Alice"
        })
        .await;
        let card = prns_contact_card::verify(&first).unwrap();
        assert_eq!(card.display_name().as_str(), "Public Alice");
        assert_eq!(card.identity_hash(), recipient.as_bytes());
        assert_eq!(card.destination_hash(), destination.as_bytes());
        assert_eq!(
            observer
                .host()
                .unwrap()
                .destination_public_key(destination)
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            card.public_identity()
        );

        // A name the card cannot carry and a stale guard both leave the
        // published name as it was.
        assert_matches!(
            identity
                .update_metadata(
                    guard,
                    core::Metadata::new("local", Some("bad\u{202e}name")).unwrap()
                )
                .await,
            Err(core::ApiError::Authority {
                reason: core::Fault::InvalidMetadata
            })
        );
        let name = "A".repeat(128);
        let current = identity
            .update_metadata(
                guard,
                core::Metadata::new("another private label", Some(&name)).unwrap(),
            )
            .await
            .unwrap();
        assert_matches!(
            identity
                .update_metadata(
                    guard,
                    core::Metadata::new("stale", Some("Stale name")).unwrap()
                )
                .await,
            Err(core::ApiError::Authority {
                reason: core::Fault::StaleMetadata
            })
        );
        let count = wire.unsolicited_announces.load(Ordering::SeqCst);
        // A route accepts an announce only with a newer whole-second stamp.
        // Waiting also shows that changing the name sends no announce.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(wire.unsolicited_announces.load(Ordering::SeqCst), count);
        let latest = announced(&host, destination, &mut cards, |card| {
            card.display_name().as_str() == name
        })
        .await;
        assert_eq!(latest.len(), prns_contact_card::MAX_CARD_BYTES);
        assert_matches!(
            prns_core::routing::announce::emit::AnnounceAppDataBytes::from_slice(&latest),
            Ok(_)
        );
        let snapshot = identity.snapshot().await.unwrap();
        assert_eq!(snapshot.identity.metadata_guard(), current);
        assert_eq!(snapshot.runtime, core::RuntimeStatus::Running);
        close(&advertiser).await;
        close(&observer).await;
        forwarder.abort();
    });
}
