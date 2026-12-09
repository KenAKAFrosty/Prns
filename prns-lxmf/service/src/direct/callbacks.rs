//! Synchronous hand-off from node callbacks to the service worker.

use std::sync::Arc;
use std::vec::Vec;

use personal_rns::interfaces::InterfaceId;
use personal_rns::routing::announce::{derive_single_destination_hash, AnnounceObservation};
use personal_rns::routing::delivery::Delivery;
use personal_rns::runtime::{Diagnostic, Message, PrnsEvent};
use personal_rns::wire::{DestinationHash, WireContext};
use prns_lxmf_wire::{
    lxmf_delivery_destination_hash, DESTINATION_HASH_LENGTH, LXMF_APP_NAME, LXMF_DELIVERY_ASPECTS,
    MAX_LINK_PACKET_WIRE_BYTES, RNS_ENCRYPTED_PACKET_MDU,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::peers::{AnnouncedIdentity, PeerJob};
use crate::health::{InboundRejection, LaneHealth, LxmfHealthState};
use crate::record::InboundCarrier;

/// Jobs each callback lane holds before it reports [`CallbackOutcome::LaneFull`].
pub const DIRECT_JOB_CAPACITY: usize = 64;
/// Largest announce app data copied for parsing.
pub const MAX_ANNOUNCE_APP_DATA_BYTES: usize = 512;

const MAX_OPPORTUNISTIC_PAYLOAD_BYTES: usize = RNS_ENCRYPTED_PACKET_MDU;

/// What a callback did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackOutcome {
    /// Queued for the worker.
    Enqueued,
    /// Not addressed to this service.
    Ignored,
    /// The announced identity does not own this `lxmf.delivery` destination.
    InvalidDestinationAssociation,
    /// Larger than this service accepts.
    Oversized,
    /// The lane was full; the event was dropped and counted.
    LaneFull,
    /// The service stopped.
    Stopped,
}

pub(crate) struct InboundJob {
    pub(crate) carrier: InboundCarrier,
    pub(crate) packet: Vec<u8>,
    pub(crate) source_interface: InterfaceId,
}

/// Callbacks to install in the node before the service starts.
#[derive(Clone)]
pub struct LxmfCallbacks {
    pub(crate) local_destination: DestinationHash,
    pub(crate) peer_jobs: mpsc::Sender<PeerJob>,
    pub(crate) inbound_jobs: mpsc::Sender<InboundJob>,
    pub(crate) health: Arc<LaneHealth>,
}

impl LxmfCallbacks {
    /// Record an announce the node accepted after checking its signature.
    /// Unverified announces must never reach this method.
    pub fn on_accepted_announce(&self, observation: &AnnounceObservation<'_>) -> CallbackOutcome {
        self.on_announce(
            observation.destination,
            AnnouncedIdentity::Known(observation.announced_identity),
            observation.app_data,
            observation.hops.0,
            observation.source_interface,
        )
    }

    /// Route one node event: Link DATA and single packets for the local
    /// destination, and announces heard.
    pub fn on_prns_event(&self, event: &PrnsEvent<'_>) -> CallbackOutcome {
        match event {
            PrnsEvent::Message(Message::Delivered(Delivery::Link(delivery))) => self.on_inbound(
                delivery.local_destination,
                InboundCarrier::Link,
                delivery.plaintext,
                delivery.source_interface,
            ),
            PrnsEvent::Message(Message::Delivered(Delivery::Single(delivery)))
                if delivery.context == WireContext::None =>
            {
                self.on_inbound(
                    Some(delivery.destination),
                    InboundCarrier::Opportunistic,
                    delivery.plaintext,
                    delivery.source_interface,
                )
            }
            PrnsEvent::Message(Message::Delivered(
                Delivery::Single(_) | Delivery::Plain(_) | Delivery::Group(_),
            )) => CallbackOutcome::Ignored,
            PrnsEvent::Diagnostic(Diagnostic::AnnounceHeard {
                destination,
                hops,
                source_interface,
                app_data,
            }) => self.on_announce(
                *destination,
                AnnouncedIdentity::Lookup,
                app_data,
                *hops,
                *source_interface,
            ),
            _ => CallbackOutcome::Ignored,
        }
    }

    pub(crate) fn on_announce(
        &self,
        destination: DestinationHash,
        identity: AnnouncedIdentity,
        app_data: &[u8],
        hops: u8,
        source_interface: InterfaceId,
    ) -> CallbackOutcome {
        if self.health.state() == LxmfHealthState::Stopped {
            return CallbackOutcome::Stopped;
        }
        if destination == self.local_destination {
            return CallbackOutcome::Ignored;
        }
        if let AnnouncedIdentity::Known(identity) = &identity {
            let derived =
                derive_single_destination_hash(identity, LXMF_APP_NAME, LXMF_DELIVERY_ASPECTS);
            if derived.ok() != Some(destination) {
                return CallbackOutcome::InvalidDestinationAssociation;
            }
        }
        if app_data.len() > MAX_ANNOUNCE_APP_DATA_BYTES {
            return CallbackOutcome::Oversized;
        }
        let job = PeerJob {
            destination,
            identity,
            app_data: app_data.to_vec(),
            hops,
            source_interface,
            observed_at: Instant::now(),
        };
        match self.peer_jobs.try_send(job) {
            Ok(()) => CallbackOutcome::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.health.drop_announce();
                CallbackOutcome::LaneFull
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.health.stop();
                CallbackOutcome::Stopped
            }
        }
    }

    pub(crate) fn on_inbound(
        &self,
        receiving_destination: Option<DestinationHash>,
        carrier: InboundCarrier,
        packet: &[u8],
        source_interface: InterfaceId,
    ) -> CallbackOutcome {
        if receiving_destination != Some(self.local_destination) {
            return CallbackOutcome::Ignored;
        }
        if self.health.state() == LxmfHealthState::Stopped {
            return CallbackOutcome::Stopped;
        }
        let maximum = match carrier {
            InboundCarrier::Link => MAX_LINK_PACKET_WIRE_BYTES,
            InboundCarrier::Opportunistic => MAX_OPPORTUNISTIC_PAYLOAD_BYTES,
        };
        if packet.len() > maximum {
            self.health.reject(InboundRejection::Oversized);
            return CallbackOutcome::Oversized;
        }
        let job = InboundJob {
            carrier,
            packet: packet.to_vec(),
            source_interface,
        };
        match self.inbound_jobs.try_send(job) {
            Ok(()) => CallbackOutcome::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.health.reject(InboundRejection::LaneFull);
                self.health.degrade();
                CallbackOutcome::LaneFull
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.health.stop();
                CallbackOutcome::Stopped
            }
        }
    }
}

pub(crate) fn is_lxmf_delivery_key(
    destination: &DestinationHash,
    public_key: &[u8; prns_lxmf_wire::IDENTITY_PUBLIC_KEY_LENGTH],
) -> bool {
    let derived: [u8; DESTINATION_HASH_LENGTH] = lxmf_delivery_destination_hash(public_key);
    &derived == destination.as_bytes()
}

#[cfg(feature = "tokio-host")]
mod host_events {
    use personal_rns::identity::IdentityHash;
    use personal_rns::interfaces::InterfaceId;
    use personal_rns::wire::DestinationHash;
    use prns_host_runtime::AuthenticatedAnnounce;

    use super::{CallbackOutcome, LxmfCallbacks};
    use crate::direct::peers::AnnouncedIdentity;
    use crate::record::InboundCarrier;

    impl LxmfCallbacks {
        /// An accepted-announce observer to install in the host embedding.
        pub fn authenticated_announce_observer(
            &self,
        ) -> impl for<'a> FnMut(AuthenticatedAnnounce<'a>) + Send + 'static {
            let callbacks = self.clone();
            move |observation| {
                let _outcome = callbacks.on_authenticated_announce(&observation);
            }
        }

        /// Record an announce the host accepted after checking its signature.
        pub fn on_authenticated_announce(
            &self,
            observation: &AuthenticatedAnnounce<'_>,
        ) -> CallbackOutcome {
            self.on_announce(
                DestinationHash::new(observation.destination.into_bytes()),
                AnnouncedIdentity::Known(IdentityHash::new(
                    observation.announced_identity.into_bytes(),
                )),
                observation.app_data,
                observation.hops,
                InterfaceId::new(observation.source_interface.into_bytes()),
            )
        }

        /// Queue Link DATA from the host's application event queue.
        pub fn on_host_link_delivery(&self, delivery: &prns_host::LinkDelivery) -> CallbackOutcome {
            self.on_inbound(
                delivery
                    .local_destination
                    .map(|destination| DestinationHash::new(destination.into_bytes())),
                InboundCarrier::Link,
                &delivery.plaintext,
                InterfaceId::new(delivery.source_interface.into_bytes()),
            )
        }

        /// Queue a single packet from the host's application event queue.
        pub fn on_host_single_delivery(
            &self,
            delivery: &prns_host::SingleDelivery,
        ) -> CallbackOutcome {
            self.on_inbound(
                Some(DestinationHash::new(delivery.destination.into_bytes())),
                InboundCarrier::Opportunistic,
                &delivery.plaintext,
                InterfaceId::new(delivery.source_interface.into_bytes()),
            )
        }
    }
}
