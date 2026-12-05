//! Send-slot and queue races, driven step by step through the public API.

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
