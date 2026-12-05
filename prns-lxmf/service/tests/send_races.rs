//! Send-slot and send-queue races, driven step by step through the public API.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use personal_rns::identity::PublicIdentityMaterial;
use personal_rns::interfaces::InterfaceId;
use personal_rns::routing::announce::AnnounceObservation;
use personal_rns::routing::links::LinkId;
use personal_rns::units::{HopCount, InstantMillis};
use personal_rns::wire::DestinationHash;
use prns_lxmf::{
    CallbackOutcome, DeliveryLimits, DirectDeliveryReceipt, DirectLimits, DirectLxmfService,
    DirectNetwork, DirectNetworkFuture, DirectSendFailure, DirectText, HistoryLimits,
    LocalLxmfIdentity, LxmfCallbacks, LxmfDelivery, NetworkAnnounceFailure, RouteKnowledge,
    SendDirectTextOutcome,
};
use tokio::sync::{Notify, Semaphore};

const WAIT: Duration = Duration::from_secs(5);

const DELIVERY: DeliveryLimits = DeliveryLimits {
    max_active_sends: 1,
    max_open_links: 4,
    link_idle_timeout: Duration::from_secs(60),
    delivery_attempts: 1,
    delivery_retry_wait: Duration::from_millis(5),
};

/// A network whose Link packets can be held until the test releases them.
struct Network {
    hold: AtomicBool,
    released: Semaphore,
    sent: Notify,
    packets: Mutex<Vec<Vec<u8>>>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            hold: AtomicBool::new(false),
            released: Semaphore::new(0),
            sent: Notify::new(),
            packets: Mutex::new(Vec::new()),
        }
    }
}

impl Network {
    async fn wait_for_packets(&self, count: usize) {
        tokio::time::timeout(WAIT, async {
            while self.packets.lock().unwrap().len() < count {
                self.sent.notified().await;
            }
        })
        .await
        .expect("the packet reaches the network");
    }
}

impl DirectNetwork for Network {
    fn route(&self, _destination: DestinationHash) -> DirectNetworkFuture<'_, RouteKnowledge> {
        Box::pin(async { RouteKnowledge::Known })
    }

    fn request_path(
        &self,
        _destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), DirectSendFailure>> {
        Box::pin(async { Ok(()) })
    }

    fn establish_link(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<LinkId, DirectSendFailure>> {
        Box::pin(async move { Ok(LinkId::new([destination.as_bytes()[0]; 16])) })
    }

    fn send_link_packet(
        &self,
        _link: LinkId,
        packet: Vec<u8>,
    ) -> DirectNetworkFuture<'_, Result<DirectDeliveryReceipt, DirectSendFailure>> {
        Box::pin(async move {
            self.packets.lock().unwrap().push(packet);
            self.sent.notify_one();
            if self.hold.load(Ordering::SeqCst) {
                self.released.acquire().await.unwrap().forget();
            }
            Ok(DirectDeliveryReceipt { rtt_millis: 1 })
        })
    }

    fn close_link(&self, _link: LinkId) -> DirectNetworkFuture<'_, ()> {
        Box::pin(async {})
    }

    fn destination_public_key(
        &self,
        _destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Option<[u8; 64]>> {
        Box::pin(async { None })
    }

    fn mark_destination_used(&self, _destination: DestinationHash) -> DirectNetworkFuture<'_, ()> {
        Box::pin(async {})
    }

    fn announce(
        &self,
        _destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), NetworkAnnounceFailure>> {
        Box::pin(async { Ok(()) })
    }
}

fn identity(seed: u8) -> LocalLxmfIdentity {
    LocalLxmfIdentity::from_secret_bytes(&[seed; 64])
}

fn announce(callbacks: &LxmfCallbacks, peer: &LocalLxmfIdentity) {
    let observation = AnnounceObservation {
        destination: peer.destination(),
        announced_identity: PublicIdentityMaterial::from_bytes(peer.public_key()).identity_hash(),
        hops: HopCount(1),
        source_interface: InterfaceId::new([7; 8]),
        arrived_at: InstantMillis(0),
        app_data: b"",
        is_path_response: false,
    };
    assert_eq!(
        callbacks.on_accepted_announce(&observation),
        CallbackOutcome::Enqueued
    );
}

fn text(destination: DestinationHash, timestamp_unix_ms: u64) -> DirectText<'static> {
    DirectText {
        destination,
        timestamp_unix_ms,
        title: b"",
        content: b"hi",
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_send_whose_caller_left_after_it_settled_frees_its_slot() {
    let (pending, callbacks) = DirectLxmfService::prepare(
        identity(1),
        DirectLimits {
            history: HistoryLimits {
                max_outbound_messages: 8,
                max_inbound_messages: 8,
                max_unverified_inbound_messages: 2,
                max_retained_bytes: 64 * 1024,
            },
            delivery: DELIVERY,
        },
    )
    .unwrap();
    let network = Arc::new(Network::default());
    let service = pending.start(network.clone()).unwrap();
    let peer = identity(2);
    announce(&callbacks, &peer);
    let wait_for = |delivered: fn(&[prns_lxmf::LxmfMessage]) -> bool| {
        let service = service.clone();
        async move {
            tokio::time::timeout(WAIT, async {
                let mut refresh = service.subscribe();
                loop {
                    let snapshot = service.snapshot().await;
                    if !snapshot.peers.is_empty() && delivered(&snapshot.messages) {
                        return;
                    }
                    refresh.changed().await.unwrap();
                }
            })
            .await
            .expect("the service reaches the expected state");
        }
    };
    wait_for(|_| true).await;

    network.hold.store(true, Ordering::SeqCst);
    let mut first = Box::pin(service.send_direct_text(text(peer.destination(), 1)));
    tokio::select! {
        biased;
        _ = first.as_mut() => panic!("the held send settled"),
        () = network.wait_for_packets(1) => {}
    }
    network.hold.store(false, Ordering::SeqCst);
    network.released.add_permits(1);
    wait_for(|messages| {
        messages
            .iter()
            .all(|message| message.delivery == LxmfDelivery::Delivered)
    })
    .await;
    drop(first);

    assert!(matches!(
        service.send_direct_text(text(peer.destination(), 2)).await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    service.stop().await.unwrap();
}

#[cfg(feature = "redb-mailbox")]
mod durable {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use prns_lxmf::{
        execute_mailbox_request, initialize_mailbox, CancelOutcome, DeliveryLimits,
        DurableLxmfService, DurableSendOutcome, LocalLxmfIdentity, LocalRecordId, LxmfDelivery,
        LxmfMessage, MailboxFuture, MailboxLimits, MailboxQuery, MailboxRequest, MailboxSubmitter,
    };
    use redb::backends::InMemoryBackend;
    use redb::Database;
    use tokio::sync::{watch, Semaphore};

    use super::{announce, identity, text, Network, DELIVERY, WAIT};

    /// The application's database owner. It can hold the send queue's next
    /// page after reading it, so the test can change the mailbox before the
    /// queue acts on that page.
    struct Owner {
        database: Database,
        replays: watch::Sender<u32>,
        hold_next_replay: AtomicBool,
        replay_held: Semaphore,
        replay_released: Semaphore,
    }

    impl Owner {
        fn new() -> Arc<Self> {
            let database = Database::builder()
                .create_with_backend(InMemoryBackend::new())
                .unwrap();
            let write = database.begin_write().unwrap();
            initialize_mailbox(
                &write,
                MailboxLimits {
                    max_outbound_records: 8,
                    max_inbound_records: 8,
                    max_unverified_inbound_records: 1,
                    max_page_rows: 8,
                },
            )
            .unwrap();
            write.commit().unwrap();
            Arc::new(Self {
                database,
                replays: watch::Sender::new(0),
                hold_next_replay: AtomicBool::new(false),
                replay_held: Semaphore::new(0),
                replay_released: Semaphore::new(0),
            })
        }
    }

    impl MailboxSubmitter for Owner {
        fn submit(&self, request: MailboxRequest) -> MailboxFuture<'_> {
            Box::pin(async move {
                // Requests are opaque outside the crate; only their Debug form names them.
                let replay = format!("{request:?}").contains("Replay");
                let reply = execute_mailbox_request(&self.database, request);
                if replay {
                    self.replays.send_modify(|count| *count += 1);
                    if self.hold_next_replay.swap(false, Ordering::SeqCst) {
                        self.replay_held.add_permits(1);
                        self.replay_released.acquire().await.unwrap().forget();
                    }
                }
                reply
            })
        }
    }

    struct Harness {
        owner: Arc<Owner>,
        network: Arc<Network>,
        service: DurableLxmfService,
        peer: LocalLxmfIdentity,
    }

    impl Harness {
        /// A started service that knows its peer and has read the empty queue once.
        async fn start(delivery: DeliveryLimits) -> Self {
            let owner = Owner::new();
            let (pending, callbacks) = DurableLxmfService::prepare(identity(1), delivery).unwrap();
            let network = Arc::new(Network::default());
            let service = pending.start(network.clone(), owner.clone()).await.unwrap();
            let peer = identity(2);
            announce(&callbacks, &peer);
            tokio::time::timeout(WAIT, async {
                let mut refresh = service.subscribe();
                while service.peers().await.is_empty() {
                    refresh.changed().await.unwrap();
                }
                owner
                    .replays
                    .subscribe()
                    .wait_for(|replays| *replays > 0)
                    .await
                    .unwrap();
            })
            .await
            .expect("the service learns its peer and reads its queue");
            Self {
                owner,
                network,
                service,
                peer,
            }
        }

        async fn queue(&self, timestamp_unix_ms: u64) -> LocalRecordId {
            let outcome = self
                .service
                .send_direct_text(text(self.peer.destination(), timestamp_unix_ms))
                .await;
            let DurableSendOutcome::Queued { local_record_id } = outcome else {
                panic!("the message was not queued: {outcome:?}");
            };
            local_record_id
        }

        async fn message(&self, local_record_id: LocalRecordId) -> LxmfMessage {
            let query = MailboxQuery {
                direction: None,
                peer: None,
                before: None,
                limit: 8,
            };
            let messages = self.service.messages(query).await.unwrap();
            messages
                .into_iter()
                .find(|message| message.local_record_id == local_record_id)
                .expect("the message is stored")
        }

        async fn wait_for(&self, local_record_id: LocalRecordId, delivery: LxmfDelivery) {
            tokio::time::timeout(WAIT, async {
                let mut refresh = self.service.subscribe();
                while self.message(local_record_id).await.delivery != delivery {
                    refresh.changed().await.unwrap();
                }
            })
            .await
            .expect("the message reaches the expected state");
        }

        fn packets(&self) -> Vec<Vec<u8>> {
            self.network.packets.lock().unwrap().clone()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_message_cancelled_while_the_queue_reads_it_is_not_sent_afterwards() {
        let harness = Harness::start(DELIVERY).await;
        harness.owner.hold_next_replay.store(true, Ordering::SeqCst);
        let cancelled = harness.queue(1).await;
        harness.owner.replay_held.acquire().await.unwrap().forget();

        let mut cancel = Box::pin(harness.service.cancel_message(cancelled));
        let early = tokio::select! {
            biased;
            outcome = cancel.as_mut() => Some(outcome),
            () = std::future::ready(()) => None,
        };
        harness.owner.replay_released.add_permits(1);
        let outcome = match early {
            Some(outcome) => outcome,
            None => cancel.await,
        };
        let sent_before_the_cancel_returned = harness.packets().len();

        let later = harness.queue(2).await;
        harness.wait_for(later, LxmfDelivery::Delivered).await;
        let message = harness.message(cancelled).await;
        let settled = match outcome {
            Ok(CancelOutcome::Cancelled) => LxmfDelivery::Cancelled,
            Ok(CancelOutcome::NotQueued) => LxmfDelivery::Delivered,
            Ok(CancelOutcome::NotFound) | Err(_) => panic!("the cancel failed: {outcome:?}"),
        };
        let sent_afterwards = harness.packets()[sent_before_the_cancel_returned..]
            .iter()
            .filter(|packet| **packet == message.exact_wire)
            .count();
        assert_eq!((message.delivery, sent_afterwards), (settled, 0));
        harness.service.stop().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_message_delivered_while_the_queue_reads_it_is_sent_once() {
        let harness = Harness::start(DeliveryLimits {
            max_active_sends: 2,
            ..DELIVERY
        })
        .await;
        harness.network.hold.store(true, Ordering::SeqCst);
        let first = harness.queue(1).await;
        harness.network.wait_for_packets(1).await;
        harness.owner.hold_next_replay.store(true, Ordering::SeqCst);
        let second = harness.queue(2).await;
        harness.owner.replay_held.acquire().await.unwrap().forget();

        harness.network.hold.store(false, Ordering::SeqCst);
        harness.network.released.add_permits(1);
        harness.wait_for(first, LxmfDelivery::Delivered).await;
        harness.owner.replay_released.add_permits(1);
        harness.wait_for(second, LxmfDelivery::Delivered).await;

        assert_eq!(
            harness.packets(),
            [
                harness.message(first).await.exact_wire,
                harness.message(second).await.exact_wire,
            ]
        );
        harness.service.stop().await.unwrap();
    }
}
