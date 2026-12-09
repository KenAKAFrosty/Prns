//! The durable service over a scripted network and an in-memory mailbox.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::vec::Vec;

use prns_lxmf_wire::MessageView;
use redb::backends::InMemoryBackend;
use redb::Database;
use tokio::sync::Semaphore;

use super::{DurableLxmfService, DurableSendOutcome, INBOUND_STORAGE_BACKLOG};
use crate::direct::tests::fake::{Call, FakeNetwork};
use crate::direct::tests::{announce, compose, identity, link_event, INTERFACE, WAIT};
use crate::direct::{
    CallbackOutcome, DeleteMessageOutcome, DeliveryLimits, DirectText, LocalLxmfIdentity,
    LxmfCallbacks, SendRefusal, DIRECT_JOB_CAPACITY, WIRE_LIMITS,
};
use crate::health::{InboundRejection, LxmfHealth, LxmfHealthState};
use crate::mailbox::error::MailboxFailure;
use crate::mailbox::limits::MailboxLimits;
use crate::mailbox::request::{
    CancelOutcome, MailboxFuture, MailboxQuery, MailboxRequest, MailboxSubmitter, Request,
    RetryOutcome,
};
use crate::mailbox::store::{execute_mailbox_request, initialize_mailbox};
use crate::record::{
    DirectSendFailure, InboundCarrier, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfMessage,
    LxmfTimestamp, LxmfVerification,
};

const DELIVERY: DeliveryLimits = DeliveryLimits {
    max_active_sends: 2,
    max_open_links: 4,
    link_idle_timeout: Duration::from_secs(60),
    delivery_attempts: 1,
    delivery_retry_wait: Duration::from_millis(5),
};

const MAILBOX: MailboxLimits = MailboxLimits {
    max_outbound_records: 8,
    max_inbound_records: 2,
    max_unverified_inbound_records: 1,
    max_page_rows: 1,
};

/// The application's database owner, which can answer busy to received
/// messages or hold them.
struct Owner {
    database: Database,
    busy_inbound: AtomicU32,
    /// While set, a received message waits here instead of being stored.
    hold_inbound: AtomicBool,
    inbound_held: Semaphore,
}

impl Owner {
    fn new() -> Arc<Self> {
        let database = Database::builder()
            .create_with_backend(InMemoryBackend::new())
            .unwrap();
        let write = database.begin_write().unwrap();
        initialize_mailbox(&write, MAILBOX).unwrap();
        write.commit().unwrap();
        Arc::new(Self {
            database,
            busy_inbound: AtomicU32::new(0),
            hold_inbound: AtomicBool::new(false),
            inbound_held: Semaphore::new(0),
        })
    }
}

impl MailboxSubmitter for Owner {
    fn submit(&self, request: MailboxRequest) -> MailboxFuture<'_> {
        Box::pin(async move {
            let inbound = matches!(request.0, Request::InsertInbound { .. });
            if inbound && self.hold_inbound.load(Ordering::SeqCst) {
                self.inbound_held.add_permits(1);
                std::future::pending::<()>().await;
            }
            let busy = match request.0 {
                Request::InsertInbound { .. } => self
                    .busy_inbound
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok(),
                Request::Start
                | Request::InsertOutbound { .. }
                | Request::CompleteAttempt { .. }
                | Request::Retry(_)
                | Request::Cancel(_)
                | Request::Delete(_)
                | Request::Prune { .. }
                | Request::List(_)
                | Request::Conversations(_)
                | Request::Replay { .. } => false,
            };
            if busy {
                return Err(MailboxFailure::Busy);
            }
            execute_mailbox_request(&self.database, request)
        })
    }
}

struct Harness {
    service: DurableLxmfService,
    callbacks: LxmfCallbacks,
    network: Arc<FakeNetwork>,
}

impl Harness {
    async fn start(owner: &Arc<Owner>) -> Self {
        let (pending, callbacks) = DurableLxmfService::prepare(identity(1), DELIVERY).unwrap();
        let network = Arc::new(FakeNetwork::default());
        let service = pending.start(network.clone(), owner.clone()).await.unwrap();
        Self {
            service,
            callbacks,
            network,
        }
    }

    /// Every stored message, newest first, read one page at a time.
    async fn messages(&self) -> Vec<LxmfMessage> {
        let mut messages: Vec<LxmfMessage> = Vec::new();
        loop {
            let query = MailboxQuery {
                direction: None,
                peer: None,
                before: messages.last().map(|message| message.local_record_id),
                limit: u32::MAX,
            };
            let page = self.service.messages(query).await.unwrap();
            if page.is_empty() {
                return messages;
            }
            messages.extend(page);
        }
    }

    async fn deliveries(&self) -> Vec<(u64, LxmfDelivery)> {
        self.messages()
            .await
            .into_iter()
            .map(|message| (message.local_record_id.get(), message.delivery))
            .collect()
    }

    async fn wait_for_deliveries(&self, expected: &[(u64, LxmfDelivery)]) {
        tokio::time::timeout(WAIT, async {
            let mut refresh = self.service.subscribe();
            while self.deliveries().await != expected {
                refresh.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn wait_for_health(&self, mut condition: impl FnMut(&LxmfHealth) -> bool) {
        tokio::time::timeout(WAIT, async {
            let mut refresh = self.service.subscribe();
            while !condition(&self.service.health()) {
                refresh.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn learn_peer(&self, peer: &LocalLxmfIdentity) {
        assert_eq!(
            self.callbacks.on_accepted_announce(&announce(peer, b"")),
            CallbackOutcome::Enqueued
        );
        tokio::time::timeout(WAIT, async {
            let mut refresh = self.service.subscribe();
            while !self
                .service
                .peers()
                .await
                .iter()
                .any(|known| known.destination == peer.destination())
            {
                refresh.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn send(&self, to: &LocalLxmfIdentity, timestamp_unix_ms: u64) -> DurableSendOutcome {
        self.service
            .send_direct_text(DirectText {
                destination: to.destination(),
                timestamp_unix_ms,
                title: b"t",
                content: b"out",
            })
            .await
    }

    fn receive(&self, from: &LocalLxmfIdentity, timestamp_unix_ms: u64) -> Vec<u8> {
        let local = self.service.local_destination();
        let wire = compose(from, local, timestamp_unix_ms, b"in");
        assert_eq!(
            self.callbacks.on_prns_event(&link_event(local, &wire)),
            CallbackOutcome::Enqueued
        );
        wire
    }

    fn sent_packets(&self) -> Vec<Vec<u8>> {
        self.network
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Send(_, packet) => Some(packet),
                Call::Establish(_) | Call::Close(_) => None,
            })
            .collect()
    }

    fn release_sends(&self) {
        self.network.hold_sends.store(false, Ordering::SeqCst);
        self.network.released.notify_waiters();
    }
}

fn queued(id: u64) -> DurableSendOutcome {
    DurableSendOutcome::Queued {
        local_record_id: LocalRecordId::new(id),
    }
}

#[tokio::test]
async fn queued_messages_are_delivered_in_the_background() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let peer = identity(2);
    harness.learn_peer(&peer).await;
    assert_eq!(
        [
            harness.send(&peer, 1_000).await,
            harness.send(&peer, 2_000).await,
            harness.send(&peer, 3_000).await,
        ],
        [queued(1), queued(2), queued(3)]
    );
    harness
        .wait_for_deliveries(&[
            (3, LxmfDelivery::Delivered),
            (2, LxmfDelivery::Delivered),
            (1, LxmfDelivery::Delivered),
        ])
        .await;
    let mut stored: Vec<_> = harness
        .messages()
        .await
        .into_iter()
        .map(|message| message.exact_wire)
        .collect();
    let mut sent = harness.sent_packets();
    stored.sort();
    sent.sort();
    assert_eq!(sent, stored);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn retry_resends_the_same_bytes() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let peer = identity(2);
    harness.learn_peer(&peer).await;
    harness
        .network
        .script_sends([Err(DirectSendFailure::HostRefused)]);
    assert_eq!(harness.send(&peer, 1_000).await, queued(1));
    harness
        .wait_for_deliveries(&[(1, LxmfDelivery::Failed(DirectSendFailure::HostRefused))])
        .await;
    assert_eq!(
        harness.service.retry_message(LocalRecordId::new(1)).await,
        Ok(RetryOutcome::Requeued)
    );
    harness
        .wait_for_deliveries(&[(1, LxmfDelivery::Delivered)])
        .await;
    let wire = harness.messages().await.remove(0).exact_wire;
    assert_eq!(harness.sent_packets(), [wire.clone(), wire]);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn cancelling_a_send_in_progress_stops_it() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let peer = identity(2);
    harness.learn_peer(&peer).await;
    harness.network.hold_sends.store(true, Ordering::SeqCst);
    assert_eq!(harness.send(&peer, 1_000).await, queued(1));
    harness
        .wait_for_deliveries(&[(1, LxmfDelivery::Sending)])
        .await;
    let id = LocalRecordId::new(1);
    assert_eq!(
        harness.service.cancel_message(id).await,
        Ok(CancelOutcome::Cancelled)
    );
    harness.release_sends();
    assert_eq!(harness.deliveries().await, [(1, LxmfDelivery::Cancelled)]);
    assert_eq!(
        [
            harness.service.delete_message(id).await,
            harness.service.delete_message(id).await,
        ],
        [
            Ok(DeleteMessageOutcome::Deleted),
            Ok(DeleteMessageOutcome::NotFound),
        ]
    );
    harness.service.stop().await.unwrap();
}

const RECEIVED: LxmfDelivery = LxmfDelivery::Received(InboundReceipt {
    verification: LxmfVerification::Verified,
    carrier: InboundCarrier::Link,
    source_interface: INTERFACE,
});

#[tokio::test]
async fn received_messages_are_stored_once() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let peer = identity(2);
    harness.network.learn_key(&peer);
    let wire = harness.receive(&peer, 1_000);
    harness.receive(&peer, 1_000);
    harness.receive(&peer, 2_000);
    harness
        .wait_for_deliveries(&[(2, RECEIVED), (1, RECEIVED)])
        .await;
    assert_eq!(
        harness.messages().await.pop(),
        Some(LxmfMessage {
            local_record_id: LocalRecordId::new(1),
            message_id: MessageView::parse_complete(&wire, WIRE_LIMITS)
                .unwrap()
                .message_id(),
            source: peer.destination(),
            destination: harness.service.local_destination(),
            timestamp: LxmfTimestamp::UnixMillis(1_000),
            title: b"t".to_vec(),
            content: b"in".to_vec(),
            exact_wire: wire,
            delivery: RECEIVED,
        })
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_busy_mailbox_is_retried_before_a_message_is_counted_as_lost() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let peer = identity(2);
    harness.network.learn_key(&peer);
    owner.busy_inbound.store(3, Ordering::SeqCst);
    harness.receive(&peer, 1_000);
    harness.wait_for_deliveries(&[(1, RECEIVED)]).await;
    owner.busy_inbound.store(u32::MAX, Ordering::SeqCst);
    harness.receive(&peer, 2_000);
    harness
        .wait_for_health(|health| !health.rejections.is_empty())
        .await;
    assert_eq!(
        harness.service.health().rejections,
        BTreeMap::from([(InboundRejection::MailboxUnavailable, 1)])
    );
    assert_eq!(harness.deliveries().await, [(1, RECEIVED)]);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn a_stalled_mailbox_holds_up_neither_the_worker_nor_its_counts() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let sender = identity(2);
    harness.network.learn_key(&sender);
    owner.hold_inbound.store(true, Ordering::SeqCst);
    harness.receive(&sender, 0);
    owner.inbound_held.acquire().await.unwrap().forget();
    let lane = u64::try_from(DIRECT_JOB_CAPACITY).unwrap();
    for timestamp in 1..=lane {
        harness.receive(&sender, timestamp);
    }
    let waiting = u64::try_from(INBOUND_STORAGE_BACKLOG).unwrap();
    harness
        .wait_for_health(|health| !health.rejections.is_empty())
        .await;
    harness.learn_peer(&identity(3)).await;
    let before_stop = harness.service.health().rejections;
    harness.service.stop().await.unwrap();
    assert_eq!(
        [before_stop, harness.service.health().rejections],
        [
            BTreeMap::from([(InboundRejection::MailboxBacklogFull, lane - waiting)]),
            BTreeMap::from([
                (InboundRejection::MailboxBacklogFull, lane - waiting),
                (InboundRejection::MailboxUnavailable, waiting),
            ]),
        ]
    );
}

#[tokio::test]
async fn a_full_inbound_quota_is_counted() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let verified = identity(2);
    harness.network.learn_key(&verified);
    for timestamp in [1_000, 2_000, 3_000] {
        harness.receive(&verified, timestamp);
    }
    harness
        .wait_for_health(|health| !health.rejections.is_empty())
        .await;
    assert_eq!(
        harness.service.health().rejections,
        BTreeMap::from([(InboundRejection::InboundHistoryFull, 1)])
    );
    assert_eq!(harness.deliveries().await, [(2, RECEIVED), (1, RECEIVED)]);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn messages_left_queued_by_a_stop_are_sent_after_a_restart() {
    let owner = Owner::new();
    let first = Harness::start(&owner).await;
    let peer = identity(2);
    first.learn_peer(&peer).await;
    first.network.hold_sends.store(true, Ordering::SeqCst);
    assert_eq!(first.send(&peer, 1_000).await, queued(1));
    first
        .wait_for_deliveries(&[(1, LxmfDelivery::Sending)])
        .await;
    first.service.stop().await.unwrap();
    assert_eq!(first.deliveries().await, [(1, LxmfDelivery::Queued)]);
    assert_eq!(
        first.send(&peer, 2_000).await,
        DurableSendOutcome::Refused(SendRefusal::LocalNodeStopped)
    );

    let second = Harness::start(&owner).await;
    second
        .wait_for_deliveries(&[(1, LxmfDelivery::Delivered)])
        .await;
    let wire = second.messages().await.remove(0).exact_wire;
    assert_eq!(
        second.network.calls(),
        [
            Call::Establish(peer.destination()),
            Call::Send(FakeNetwork::link(1), wire),
        ]
    );
    second.service.stop().await.unwrap();
}

#[tokio::test]
async fn a_send_stopped_by_the_node_stays_queued() {
    let owner = Owner::new();
    let harness = Harness::start(&owner).await;
    let peer = identity(2);
    harness.learn_peer(&peer).await;
    harness
        .network
        .script_sends([Err(DirectSendFailure::LocalNodeStopped)]);
    assert_eq!(harness.send(&peer, 1_000).await, queued(1));
    harness
        .wait_for_health(|health| health.state == LxmfHealthState::Stopped)
        .await;
    harness
        .wait_for_deliveries(&[(1, LxmfDelivery::Queued)])
        .await;
    assert_eq!(harness.sent_packets().len(), 1);
    harness.service.stop().await.unwrap();
}
