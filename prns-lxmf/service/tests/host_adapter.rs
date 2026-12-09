//! [`PrnsDirectNetwork`] against real hosts joined by an in-memory interface.

#![cfg(feature = "tokio-host")]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::Path;
use std::time::Duration;

use personal_rns::identity::destination_identity::{
    DestinationIdentities, DestinationIdentityRetentionState, HeapDestinationIdentityTable,
    UNUSED_DESTINATION_LINGER_MILLIS, USED_DESTINATION_LINGER_MILLIS,
};
use personal_rns::interfaces::{
    AnnounceBandwidthCap, BitrateBps, EgressCapability, IngressCapability, InterfaceCapabilities,
    InterfaceCommonPolicy, InterfaceDescriptor, InterfaceGravity, InterfaceId, InterfaceKind,
    InterfaceMode, ReportsStatus, TransportCapability,
};
use personal_rns::manifold::interface_seam::{Interface, InterfaceSeam};
use personal_rns::persistence::{
    read_destination_identities_snapshot, FileStore, PersistedStore, SnapshotRegion,
};
use personal_rns::routing::announce::stored::HeapAnnounceAppData;
use personal_rns::runtime::RoutingControl;
use personal_rns::units::InstantMillis;
use personal_rns::wire::{DestinationHash, BROADCAST_MTU};
use prns_host::{
    DestinationConfig, HostConfig, HostRole, IdentityConfig, PersistenceConfig, PrnsLimits,
};
use prns_host_runtime::owner::OwnedSession;
use prns_host_runtime::{HostEmbedding, HostPreparedAttachment};
use prns_lxmf::{
    prepare_local_lxmf_destination, DirectNetwork, DirectSendFailure, PrnsDirectNetwork,
    RouteKnowledge,
};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);

struct AnnounceInterface {
    descriptor: InterfaceDescriptor,
    inbound: mpsc::UnboundedReceiver<Vec<u8>>,
    outbound: mpsc::UnboundedSender<Vec<u8>>,
}

impl Interface for AnnounceInterface {
    const HW_MTU: usize = BROADCAST_MTU;
    const KIND: InterfaceKind = InterfaceKind::Loopback;

    fn descriptor(&self) -> InterfaceDescriptor {
        self.descriptor
    }

    fn channel_tag(&self) -> &[u8] {
        self.descriptor.id.as_bytes()
    }

    async fn run<Seam: InterfaceSeam>(mut self, mut seam: Seam) {
        loop {
            tokio::select! {
                inbound = self.inbound.recv() => match inbound {
                    Some(bytes) => seam.next_inbound(&bytes).await,
                    None => return,
                },
                outbound = seam.next_outbound() => {
                    let _sent = self.outbound.send(outbound.to_vec());
                }
            }
        }
    }
}

impl ReportsStatus for AnnounceInterface {}

fn descriptor(id: u8) -> InterfaceDescriptor {
    InterfaceDescriptor {
        id: InterfaceId::new([id; 8]),
        capabilities: InterfaceCapabilities {
            ingress: IngressCapability::Enabled,
            egress: EgressCapability::Enabled(TransportCapability::CrossInterfaceOnly),
        },
        mode: InterfaceMode::Full,
        gravity: InterfaceGravity::ZERO,
        bitrate: BitrateBps::guess(1_000_000),
        hardware_mtu: None,
        announce_rate_limit: None,
        announce_bandwidth_cap: AnnounceBandwidthCap::Unlimited,
        airtime_duty_cycle: None,
        common: InterfaceCommonPolicy::RNS_DEFAULT,
    }
}

fn interface_pair() -> (AnnounceInterface, AnnounceInterface) {
    let (to_sender, sender_inbound) = mpsc::unbounded_channel();
    let (to_receiver, receiver_inbound) = mpsc::unbounded_channel();
    (
        AnnounceInterface {
            descriptor: descriptor(0xA3),
            inbound: sender_inbound,
            outbound: to_receiver,
        },
        AnnounceInterface {
            descriptor: descriptor(0xB4),
            inbound: receiver_inbound,
            outbound: to_sender,
        },
    )
}

fn config(destinations: Vec<DestinationConfig>, directory: Option<&Path>) -> HostConfig {
    HostConfig {
        identity: IdentityConfig::GenerateEphemeral,
        persistence: directory.map_or(PersistenceConfig::Ephemeral, |path| {
            PersistenceConfig::Directory {
                path: path.to_str().unwrap().to_owned(),
            }
        }),
        role: HostRole::Endpoint,
        destinations,
        required_capabilities: vec![],
        limits: PrnsLimits::balanced(),
    }
}

fn embedding(interface: AnnounceInterface) -> HostEmbedding {
    HostEmbedding {
        prepare_interfaces: Some(Box::new(move |client| {
            Ok(vec![HostPreparedAttachment::Interface {
                attachment: client.protocols().add_interface(interface),
                kind: prns_host::InterfaceKind::Pipe,
            }])
        })),
        ..HostEmbedding::default()
    }
}

async fn wait_for_key(
    network: &PrnsDirectNetwork,
    destination: DestinationHash,
    public_key: [u8; 64],
) {
    tokio::time::timeout(WAIT, async {
        loop {
            if network.destination_public_key(destination).await == Some(public_key)
                && network.route(destination).await == RouteKnowledge::Known
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a real authenticated announce supplies the key and route");
}

async fn wait_for_link_count(host: &prns_host_runtime::owner::HostClient, expected: u32) {
    tokio::time::timeout(WAIT, async {
        while host.snapshot().await.unwrap().active_link_count != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the host reaches the expected Link count");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_links_stay_open_between_sends_and_close_on_request_or_fence() {
    use prns_host_runtime::{service_scope::HostServiceScope, ApplicationEventDispatch};
    use std::sync::{Arc, OnceLock};

    let (local, local_destination) =
        prepare_local_lxmf_destination(personal_rns::identity::Zeroizing::new([0x61; 64]), "")
            .unwrap();
    let (remote, remote_destination) =
        prepare_local_lxmf_destination(personal_rns::identity::Zeroizing::new([0x62; 64]), "")
            .unwrap();
    let (sender_interface, receiver_interface) = interface_pair();
    let scope_events = Arc::new(OnceLock::<HostServiceScope>::new());
    let callback = scope_events.clone();
    let mut sender_embedding = embedding(sender_interface);
    sender_embedding.application_events = ApplicationEventDispatch::EmbeddingCallback;
    sender_embedding.on_event = Some(Box::new(move |event| {
        if let Some(scope) = callback.get() {
            scope.on_event_ref(&event);
        }
    }));
    let sender =
        OwnedSession::open_with_embedding(config(vec![local_destination], None), sender_embedding)
            .await
            .unwrap();
    let receiver = OwnedSession::open_with_embedding(
        config(vec![remote_destination], None),
        embedding(receiver_interface),
    )
    .await
    .unwrap();
    let identity = personal_rns::identity::PublicIdentityMaterial::from_bytes(local.public_key())
        .identity_hash();
    let scope = HostServiceScope::new(
        sender.client(),
        prns_host::IdentityHash::new(*identity.as_bytes()),
        vec![prns_host::DestinationHash::new(
            *local.destination().as_bytes(),
        )],
        2,
        1,
    )
    .unwrap();
    assert!(scope_events.set(scope.clone()).is_ok());
    let network = PrnsDirectNetwork::scoped(scope.clone());
    let peer = PrnsDirectNetwork::new(receiver.client());
    peer.announce(remote.destination()).await.unwrap();
    wait_for_key(&network, remote.destination(), remote.public_key()).await;
    let owned = |link: personal_rns::routing::links::LinkId| {
        scope.owns_link(prns_host::LinkId::new(*link.as_bytes()))
    };

    let link = network.establish_link(remote.destination()).await.unwrap();
    for packet in [vec![1], vec![2]] {
        assert!(network.send_link_packet(link, packet).await.is_ok());
    }
    assert!(
        owned(link),
        "a delivered packet leaves the Link open for reuse"
    );

    let mut release = Vec::new();
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (finish, wait) = tokio::sync::oneshot::channel();
        let actor = scope.clone();
        tasks.push(tokio::spawn(async move {
            actor
                .protocol_operation(move |_| async move {
                    let _ = entered.send(());
                    let _ = wait.await;
                })
                .await
                .unwrap();
        }));
        ready.await.unwrap();
        release.push(finish);
    }
    assert_eq!(
        network.send_link_packet(link, vec![3]).await,
        Err(DirectSendFailure::Busy)
    );
    network.close_link(link).await;
    tokio::time::timeout(WAIT, async {
        while owned(link) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closing works even while the scope's operation lane is full");
    for finish in release {
        finish.send(()).unwrap();
    }
    for task in tasks {
        task.await.unwrap();
    }

    let foreign = PrnsDirectNetwork::new(sender.client());
    let foreign_link = foreign.establish_link(remote.destination()).await.unwrap();
    assert_eq!(
        network.send_link_packet(foreign_link, vec![4]).await,
        Err(DirectSendFailure::HostRefused)
    );
    network.close_link(foreign_link).await;
    assert_eq!(
        sender.client().snapshot().await.unwrap().active_link_count,
        1,
        "a scoped adapter never closes another owner's Link"
    );
    foreign.close_link(foreign_link).await;
    wait_for_link_count(&sender.client(), 0).await;

    let link = network.establish_link(remote.destination()).await.unwrap();
    scope.fence();
    assert_eq!(
        network.send_link_packet(link, vec![5]).await,
        Err(DirectSendFailure::LocalNodeStopped)
    );
    network.close_link(link).await;
    scope.wait_drained().await;
    tokio::time::timeout(WAIT, async {
        while !scope.outgoing_links().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a fenced scope still closes its own Link");
    assert!(sender.client().snapshot().await.unwrap().runtime.running);
    sender.stop().await.unwrap();
    receiver.stop().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn production_key_use_is_bounded_persisted_and_restored_without_a_route() {
    let directory = tempfile::tempdir().unwrap();
    let (used_identity, used_destination) =
        prepare_local_lxmf_destination(personal_rns::identity::Zeroizing::new([0x35; 64]), "")
            .unwrap();
    let (unused_identity, unused_destination) =
        prepare_local_lxmf_destination(personal_rns::identity::Zeroizing::new([0x57; 64]), "")
            .unwrap();
    let used_hash = used_identity.destination();
    let unused_hash = unused_identity.destination();
    let (sender_interface, receiver_interface) = interface_pair();
    let receiver = OwnedSession::open_with_embedding(
        config(vec![], Some(directory.path())),
        embedding(receiver_interface),
    )
    .await
    .unwrap();
    let sender = OwnedSession::open_with_embedding(
        config(vec![used_destination, unused_destination], None),
        embedding(sender_interface),
    )
    .await
    .unwrap();
    let sender_network = PrnsDirectNetwork::new(sender.client());
    let receiver_network = PrnsDirectNetwork::new(receiver.client());
    sender_network.announce(used_hash).await.unwrap();
    sender_network.announce(unused_hash).await.unwrap();
    wait_for_key(&receiver_network, used_hash, used_identity.public_key()).await;
    wait_for_key(&receiver_network, unused_hash, unused_identity.public_key()).await;

    let services = receiver.client().service_client().unwrap();
    // Commands in one manifold batch share its start time. Bracket the mark
    // with engine observations so all three timestamps use that same clock.
    let engine_time = async || {
        tokio::time::timeout(WAIT, services.protocols().engine_inspection_snapshot())
            .await
            .expect("receiver's engine clock query settles")
            .expect("receiver's engine is running")
            .engine_time_millis
    };
    let before_use = engine_time().await;
    tokio::time::timeout(WAIT, receiver_network.mark_destination_used(used_hash))
        .await
        .expect("production adapter settles the host retention command");
    let after_use = engine_time().await;
    for destination in [used_hash, unused_hash] {
        services.protocols().drop_route(destination).await.unwrap();
        assert_eq!(
            receiver_network.route(destination).await,
            RouteKnowledge::Unknown
        );
    }
    sender.stop().await.unwrap();
    receiver.stop().await.unwrap();
    tokio::time::timeout(WAIT, receiver_network.mark_destination_used(used_hash))
        .await
        .expect("marking use after host shutdown is harmless");

    // Inspect only what the real host wrote; no persistence bytes or key rows are edited.
    let store = FileStore::new(directory.path());
    let region = SnapshotRegion::DestinationIdentities;
    let mut bytes = vec![0; store.stored_len(region).unwrap().unwrap()];
    let snapshot = store.load(region, &mut bytes).unwrap().unwrap();
    let rows = read_destination_identities_snapshot(snapshot)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let used = rows
        .iter()
        .find(|row| row.destination == used_hash)
        .unwrap();
    let unused = rows
        .iter()
        .find(|row| row.destination == unused_hash)
        .unwrap();
    assert_eq!(
        used.public_keys.public_key_bytes(),
        used_identity.public_key()
    );
    assert_eq!(
        unused.retention,
        DestinationIdentityRetentionState::NeverUsed
    );
    let DestinationIdentityRetentionState::UsedAt(used_at) = used.retention else {
        panic!("key use must persist finite UsedAt retention, never a permanent pin");
    };
    assert!(
        (before_use..=after_use).contains(&used_at.0),
        "persisted key-use time {used_at:?} outside engine observations {before_use}..={after_use}"
    );

    // Native hosts own separate Tokio runtimes, so caller paused time cannot advance them.
    // Exercise the public retention policy with exact persisted rows and controlled time.
    let mut retained =
        DestinationIdentities::<HeapDestinationIdentityTable, HeapAnnounceAppData>::default();
    for row in [used, unused] {
        retained
            .restore(
                row.destination,
                row.public_keys,
                row.app_data,
                row.announced_at,
                row.retention,
            )
            .unwrap();
    }
    let after_unused_expiry = InstantMillis(
        used.announced_at.0.max(unused.announced_at.0) + UNUSED_DESTINATION_LINGER_MILLIS + 1,
    );
    assert_eq!(retained.cull_expired(after_unused_expiry, |_| false), 1);
    assert!(retained.get(&unused.destination).is_none());
    assert!(retained.get(&used.destination).is_some());
    let used_expiry = InstantMillis(used_at.0 + USED_DESTINATION_LINGER_MILLIS + 1);
    assert_eq!(retained.expiry_at(&used.destination), Some(used_expiry));
    assert_eq!(
        retained.cull_expired(InstantMillis(used_expiry.0 - 1), |_| false),
        0
    );
    assert_eq!(retained.cull_expired(used_expiry, |_| false), 1);

    let restarted = OwnedSession::open(config(vec![], Some(directory.path())))
        .await
        .unwrap();
    let restarted_network = PrnsDirectNetwork::new(restarted.client());
    assert_eq!(
        restarted_network.route(used_hash).await,
        RouteKnowledge::Unknown
    );
    assert_eq!(
        restarted_network.destination_public_key(used_hash).await,
        Some(used_identity.public_key()),
    );
    restarted.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_reuses_one_link_per_peer_and_closes_it_on_stop() {
    use prns_host::{CommandOutcome, HostCommand};
    use prns_host_runtime::ApplicationEventDispatch;
    use prns_lxmf::{
        DeliveryLimits, DirectLimits, DirectLxmfService, DirectText, HistoryLimits,
        SendDirectTextOutcome, PYTHON_DELIVERY_ATTEMPTS, PYTHON_LINK_IDLE_TIMEOUT,
    };
    use std::sync::Arc;

    let (local, local_destination) =
        prepare_local_lxmf_destination(personal_rns::identity::Zeroizing::new([0x71; 64]), "")
            .unwrap();
    let (remote, remote_destination) = prepare_local_lxmf_destination(
        personal_rns::identity::Zeroizing::new([0x72; 64]),
        "Remote",
    )
    .unwrap();
    let (pending, callbacks) = DirectLxmfService::prepare(
        local,
        DirectLimits {
            history: HistoryLimits {
                max_outbound_messages: 8,
                max_inbound_messages: 8,
                max_unverified_inbound_messages: 2,
                max_retained_bytes: 64 * 1024,
            },
            delivery: DeliveryLimits {
                max_active_sends: 2,
                max_open_links: 2,
                link_idle_timeout: PYTHON_LINK_IDLE_TIMEOUT,
                delivery_attempts: PYTHON_DELIVERY_ATTEMPTS,
                delivery_retry_wait: Duration::from_millis(100),
            },
        },
    )
    .unwrap();
    let (sender_interface, receiver_interface) = interface_pair();
    let mut sender_embedding = embedding(sender_interface);
    sender_embedding.application_events = ApplicationEventDispatch::EmbeddingCallback;
    sender_embedding.accepted_announces =
        Some(Box::new(callbacks.authenticated_announce_observer()));
    sender_embedding.on_event = Some(Box::new(move |event| {
        let _ = callbacks.on_prns_event(&event);
    }));
    let sender =
        OwnedSession::open_with_embedding(config(vec![local_destination], None), sender_embedding)
            .await
            .unwrap();
    let receiver = OwnedSession::open_with_embedding(
        config(vec![remote_destination], None),
        embedding(receiver_interface),
    )
    .await
    .unwrap();
    let network = Arc::new(PrnsDirectNetwork::new(sender.client()));
    let peer = PrnsDirectNetwork::new(receiver.client());
    let service = pending.start(network.clone()).unwrap();
    peer.announce(remote.destination()).await.unwrap();
    wait_for_key(&network, remote.destination(), remote.public_key()).await;
    let foreign = sender
        .client()
        .execute(HostCommand::EstablishLink {
            destination: prns_host::DestinationHash::new(*remote.destination().as_bytes()),
        })
        .await
        .unwrap()
        .unwrap();
    let CommandOutcome::LinkEstablished { link_id, .. } = foreign else {
        panic!("a foreign owner establishes its own Link");
    };

    for timestamp in 1..=3 {
        let outcome = service
            .send_direct_text(DirectText {
                destination: remote.destination(),
                timestamp_unix_ms: timestamp,
                title: b"",
                content: b"reused",
            })
            .await;
        assert!(matches!(outcome, SendDirectTextOutcome::Delivered { .. }));
        assert_eq!(
            sender.client().snapshot().await.unwrap().active_link_count,
            2
        );
    }
    service.stop().await.unwrap();
    wait_for_link_count(&sender.client(), 1).await;
    assert!(matches!(
        sender
            .client()
            .execute(HostCommand::SendLinkPacket {
                link_id,
                payload: vec![9],
            })
            .await
            .unwrap()
            .unwrap(),
        CommandOutcome::PacketDelivered { .. }
    ));
    sender.stop().await.unwrap();
    receiver.stop().await.unwrap();
}

#[cfg(feature = "redb-mailbox")]
mod durable {
    use std::path::Path;
    use std::sync::Arc;

    use personal_rns::identity::Zeroizing;
    use prns_host_runtime::owner::OwnedSession;
    use prns_host_runtime::ApplicationEventDispatch;
    use prns_lxmf::{
        execute_mailbox_request, initialize_mailbox, prepare_local_lxmf_destination,
        validate_mailbox, DeliveryLimits, DirectNetwork, DirectText, DurableLxmfService,
        DurableSendOutcome, LxmfDelivery, MailboxFuture, MailboxLimits, MailboxQuery,
        MailboxRequest, MailboxSubmitter, PrnsDirectNetwork, PYTHON_DELIVERY_ATTEMPTS,
        PYTHON_LINK_IDLE_TIMEOUT,
    };

    use super::{config, embedding, interface_pair, wait_for_key, WAIT};

    const MAILBOX: MailboxLimits = MailboxLimits {
        max_outbound_records: 8,
        max_inbound_records: 8,
        max_unverified_inbound_records: 2,
        max_page_rows: 8,
    };

    const DELIVERY: DeliveryLimits = DeliveryLimits {
        max_active_sends: 2,
        max_open_links: 2,
        link_idle_timeout: PYTHON_LINK_IDLE_TIMEOUT,
        delivery_attempts: PYTHON_DELIVERY_ATTEMPTS,
        delivery_retry_wait: std::time::Duration::from_millis(100),
    };

    const EVERYTHING: MailboxQuery = MailboxQuery {
        direction: None,
        peer: None,
        before: None,
        limit: u32::MAX,
    };

    struct FileMailbox(redb::Database);

    impl MailboxSubmitter for FileMailbox {
        fn submit(&self, request: MailboxRequest) -> MailboxFuture<'_> {
            Box::pin(async move { execute_mailbox_request(&self.0, request) })
        }
    }

    struct Generation {
        service: DurableLxmfService,
        sender: Arc<OwnedSession>,
        receiver: Arc<OwnedSession>,
    }

    /// Open the mailbox file and start a durable sender and a plain receiver
    /// that have heard each other.
    async fn start(path: &Path) -> (Generation, Arc<FileMailbox>) {
        let database = redb::Database::create(path).unwrap();
        let write = database.begin_write().unwrap();
        if write.list_tables().unwrap().next().is_none() {
            initialize_mailbox(&write, MAILBOX).unwrap();
        }
        write.commit().unwrap();
        let mailbox = Arc::new(FileMailbox(database));
        let (local, local_destination) =
            prepare_local_lxmf_destination(Zeroizing::new([0x81; 64]), "").unwrap();
        let (remote, remote_destination) =
            prepare_local_lxmf_destination(Zeroizing::new([0x82; 64]), "Remote").unwrap();
        let (pending, callbacks) = DurableLxmfService::prepare(local, DELIVERY).unwrap();
        let (sender_interface, receiver_interface) = interface_pair();
        let mut sender_embedding = embedding(sender_interface);
        sender_embedding.application_events = ApplicationEventDispatch::EmbeddingCallback;
        sender_embedding.accepted_announces =
            Some(Box::new(callbacks.authenticated_announce_observer()));
        sender_embedding.on_event = Some(Box::new(move |event| {
            let _ = callbacks.on_prns_event(&event);
        }));
        let sender = OwnedSession::open_with_embedding(
            config(vec![local_destination], None),
            sender_embedding,
        )
        .await
        .unwrap();
        let receiver = OwnedSession::open_with_embedding(
            config(vec![remote_destination], None),
            embedding(receiver_interface),
        )
        .await
        .unwrap();
        let network = Arc::new(PrnsDirectNetwork::new(sender.client()));
        let service = pending
            .start(network.clone(), mailbox.clone())
            .await
            .unwrap();
        PrnsDirectNetwork::new(receiver.client())
            .announce(remote.destination())
            .await
            .unwrap();
        wait_for_key(&network, remote.destination(), remote.public_key()).await;
        let generation = Generation {
            service,
            sender,
            receiver,
        };
        (generation, mailbox)
    }

    impl Generation {
        async fn send(&self, timestamp_unix_ms: u64) -> DurableSendOutcome {
            let destination = self.service.peers().await[0].destination;
            self.service
                .send_direct_text(DirectText {
                    destination,
                    timestamp_unix_ms,
                    title: b"",
                    content: b"durable",
                })
                .await
        }

        async fn wait_until_delivered(&self, count: usize) {
            tokio::time::timeout(WAIT, async {
                let mut refresh = self.service.subscribe();
                loop {
                    let messages = self.service.messages(EVERYTHING).await.unwrap();
                    if messages.len() == count
                        && messages
                            .iter()
                            .all(|message| message.delivery == LxmfDelivery::Delivered)
                    {
                        return;
                    }
                    refresh.changed().await.unwrap();
                }
            })
            .await
            .expect("real Link proofs settle the durable sends");
        }

        async fn stop(self) {
            self.service.stop().await.unwrap();
            self.sender.stop().await.unwrap();
            self.receiver.stop().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn durable_sends_survive_reopening_the_database_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mailbox.redb");

        let (first, mailbox) = start(&path).await;
        assert!(matches!(
            first.send(1).await,
            DurableSendOutcome::Queued { local_record_id } if local_record_id.get() == 1
        ));
        first.wait_until_delivered(1).await;
        first.stop().await;
        assert_eq!(validate_mailbox(&mailbox.0), Ok(MAILBOX));
        drop(mailbox);

        let (second, mailbox) = start(&path).await;
        assert!(matches!(
            second.send(2).await,
            DurableSendOutcome::Queued { local_record_id } if local_record_id.get() == 2
        ));
        second.wait_until_delivered(2).await;
        second.stop().await;
        assert_eq!(validate_mailbox(&mailbox.0), Ok(MAILBOX));
    }
}
