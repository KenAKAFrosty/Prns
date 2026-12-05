//! Service behaviour over a scripted network.

mod discovery;
pub(crate) mod fake;
mod inbound;
mod lifecycle;
mod outbound;

use std::sync::Arc;
use std::time::Duration;
use std::vec::Vec;

use personal_rns::identity::OpenedBy;
use personal_rns::interfaces::InterfaceId;
use personal_rns::routing::announce::AnnounceObservation;
use personal_rns::routing::delivery::{Delivery, LinkDelivery, SingleDelivery};
use personal_rns::routing::links::LinkId;
use personal_rns::runtime::{Message, PrnsEvent};
use personal_rns::units::{HopCount, InstantMillis};
use personal_rns::wire::{DestinationHash, WireContext};
use prns_lxmf_wire::{
    compose_basic_direct_lxmf, BasicLxmf, OutgoingFields, MAX_LINK_PACKET_WIRE_BYTES,
};

use super::{
    DeliveryLimits, DirectLimits, DirectLxmfService, HistoryLimits, LocalLxmfIdentity,
    LxmfCallbacks, LxmfSnapshot,
};
use crate::direct::CallbackOutcome;
use fake::FakeNetwork;

pub(crate) const WAIT: Duration = Duration::from_secs(5);
pub(crate) const INTERFACE: InterfaceId = InterfaceId::new([7; 8]);
const LOCAL_SECRET: [u8; 64] = [1; 64];

pub(super) const LIMITS: DirectLimits = DirectLimits {
    history: HistoryLimits {
        max_outbound_messages: 8,
        max_inbound_messages: 8,
        max_unverified_inbound_messages: 2,
        max_retained_bytes: 64 * 1024,
    },
    delivery: DeliveryLimits {
        max_active_sends: 4,
        max_open_links: 4,
        link_idle_timeout: Duration::from_secs(60),
        delivery_attempts: 3,
        delivery_retry_wait: Duration::from_millis(5),
    },
};

struct Harness {
    service: DirectLxmfService,
    callbacks: LxmfCallbacks,
    network: Arc<FakeNetwork>,
}

impl Harness {
    async fn start(limits: DirectLimits) -> Self {
        let (pending, callbacks) =
            DirectLxmfService::prepare(LocalLxmfIdentity::from_secret_bytes(&LOCAL_SECRET), limits)
                .unwrap();
        let network = Arc::new(FakeNetwork::default());
        let service = pending.start(network.clone()).unwrap();
        Self {
            service,
            callbacks,
            network,
        }
    }

    fn local(&self) -> DestinationHash {
        self.service.local_destination()
    }

    async fn wait_until(&self, mut condition: impl FnMut(&LxmfSnapshot) -> bool) -> LxmfSnapshot {
        tokio::time::timeout(WAIT, async {
            let mut refresh = self.service.subscribe();
            loop {
                let snapshot = self.service.snapshot().await;
                if condition(&snapshot) {
                    return snapshot;
                }
                refresh.changed().await.unwrap();
            }
        })
        .await
        .unwrap()
    }

    async fn learn_peer(&self, peer: &LocalLxmfIdentity, app_data: &[u8]) {
        assert_eq!(
            self.callbacks
                .on_accepted_announce(&announce(peer, app_data)),
            CallbackOutcome::Enqueued
        );
        let destination = peer.destination();
        self.wait_until(|snapshot| {
            snapshot
                .peers
                .iter()
                .any(|known| known.destination == destination)
        })
        .await;
    }
}

pub(crate) fn identity(seed: u8) -> LocalLxmfIdentity {
    LocalLxmfIdentity::from_secret_bytes(&[seed; 64])
}

pub(crate) fn announce<'a>(
    peer: &LocalLxmfIdentity,
    app_data: &'a [u8],
) -> AnnounceObservation<'a> {
    AnnounceObservation {
        destination: peer.destination(),
        announced_identity: personal_rns::identity::PublicIdentityMaterial::from_bytes(
            peer.public_key(),
        )
        .identity_hash(),
        hops: HopCount(2),
        source_interface: INTERFACE,
        arrived_at: InstantMillis(0),
        app_data,
        is_path_response: false,
    }
}

pub(crate) fn compose(
    from: &LocalLxmfIdentity,
    to: DestinationHash,
    timestamp_unix_ms: u64,
    content: &[u8],
) -> Vec<u8> {
    let mut output = [0_u8; MAX_LINK_PACKET_WIRE_BYTES];
    let prepared = compose_basic_direct_lxmf(
        &BasicLxmf {
            destination: *to.as_bytes(),
            source: *from.destination().as_bytes(),
            timestamp_unix_ms,
            title: b"t",
            content,
            fields: OutgoingFields::Empty,
        },
        from,
        &mut output,
    )
    .unwrap();
    output[..prepared.wire_len()].to_vec()
}

pub(crate) fn link_event(local: DestinationHash, packet: &[u8]) -> PrnsEvent<'_> {
    PrnsEvent::Message(Message::Delivered(Delivery::Link(LinkDelivery {
        link_id: LinkId::new([9; 16]),
        local_destination: Some(local),
        plaintext: packet,
        arrived_at: InstantMillis(0),
        source_interface: INTERFACE,
    })))
}

pub(crate) fn single_event(local: DestinationHash, packet: &[u8]) -> PrnsEvent<'_> {
    PrnsEvent::Message(Message::Delivered(Delivery::Single(SingleDelivery {
        destination: local,
        context: WireContext::None,
        plaintext: packet,
        opened_by: OpenedBy::IdentityKey,
        arrived_at: InstantMillis(0),
        source_interface: INTERFACE,
    })))
}
