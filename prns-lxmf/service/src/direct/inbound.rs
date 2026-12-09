//! Worker-side handling of received messages and announces.

use std::time::Duration;
use std::vec::Vec;

use personal_rns::identity::PublicIdentityMaterial;
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::{
    CarrierIngress, MessageView, StampPolicy, WireLimits, ABSOLUTE_MAX_NESTING_DEPTH,
    MAX_LINK_PACKET_WIRE_BYTES,
};

use super::callbacks::{is_lxmf_delivery_key, InboundJob};
use super::engine::VerifiedInbound;
use super::history::MessageContent;
use super::network::DirectNetwork;
use super::peers::{AnnouncedIdentity, AuthenticatedPeer, ObserveOutcome, PeerJob};
use super::Shared;
use crate::health::InboundRejection;
use crate::record::{InboundCarrier, InboundReceipt, LxmfTimestamp, LxmfVerification};

const KEY_USE_RETENTION_TIMEOUT: Duration = Duration::from_secs(1);

/// Bounds for parsing a received or stored message.
pub(crate) const WIRE_LIMITS: WireLimits = WireLimits {
    max_wire_bytes: MAX_LINK_PACKET_WIRE_BYTES,
    max_value_bytes: MAX_LINK_PACKET_WIRE_BYTES,
    max_container_items: 128,
    max_total_values: 512,
    max_scan_steps: 8_192,
    max_nesting_depth: ABSOLUTE_MAX_NESTING_DEPTH,
};

pub(crate) async fn mark_key_used(network: &dyn DirectNetwork, destination: DestinationHash) {
    let _bounded = tokio::time::timeout(
        KEY_USE_RETENTION_TIMEOUT,
        network.mark_destination_used(destination),
    )
    .await;
}

pub(crate) async fn process_peer(shared: &Shared, job: PeerJob) {
    let identity = match job.identity {
        AnnouncedIdentity::Known(identity) => identity,
        AnnouncedIdentity::Lookup => {
            let destination = job.destination;
            let (cached, non_lxmf) = {
                let peers = shared.peers.lock().await;
                (
                    peers.known_identity(&destination),
                    peers.is_known_non_lxmf(&destination),
                )
            };
            if non_lxmf {
                return;
            }
            match cached {
                Some(identity) => identity,
                None => {
                    let Some(public_key) = shared.network.destination_public_key(destination).await
                    else {
                        return;
                    };
                    if !is_lxmf_delivery_key(&destination, &public_key) {
                        shared.peers.lock().await.remember_non_lxmf(destination);
                        return;
                    }
                    PublicIdentityMaterial::from_bytes(public_key).identity_hash()
                }
            }
        }
    };
    let outcome = shared
        .peers
        .lock()
        .await
        .observe(AuthenticatedPeer { job, identity });
    match outcome {
        ObserveOutcome::Recorded => shared.notify(),
        ObserveOutcome::Stale => {}
    }
}

enum SourceCheck {
    Verified,
    Unknown,
    Invalid,
}

/// Parse and verify one received message, counting every rejection.
pub(crate) async fn process_inbound(shared: &Shared, job: InboundJob) -> Option<VerifiedInbound> {
    let local = *shared.local_destination.as_bytes();
    let ingress = match job.carrier {
        InboundCarrier::Link => CarrierIngress::LinkDataContextNone {
            expected_destination: &local,
            payload: &job.packet,
        },
        InboundCarrier::Opportunistic => CarrierIngress::Opportunistic {
            implied_destination: &local,
            payload: &job.packet,
        },
    };
    let message = match MessageView::parse_ingress(ingress, WIRE_LIMITS) {
        Ok(message) => message,
        Err(error) => {
            shared
                .health
                .reject(InboundRejection::Malformed(error.kind()));
            return None;
        }
    };
    let source = DestinationHash::new(*message.source_hash());
    let verification = match check_source(shared.network.as_ref(), message, source).await {
        SourceCheck::Verified => LxmfVerification::Verified,
        SourceCheck::Unknown => LxmfVerification::SourceUnknown,
        SourceCheck::Invalid => {
            shared.health.reject(InboundRejection::InvalidSignature);
            return None;
        }
    };
    let payload = message.payload();
    let content = MessageContent {
        message_id: message.message_id(),
        source,
        destination: shared.local_destination,
        timestamp: LxmfTimestamp::from_seconds(payload.timestamp()),
        title: payload.title().as_bytes().to_vec(),
        content: payload.content().as_bytes().to_vec(),
        exact_wire: normalized_wire(&local, job.carrier, &job.packet),
    };
    let receipt = InboundReceipt {
        verification,
        carrier: job.carrier,
        source_interface: job.source_interface,
    };
    Some(VerifiedInbound { content, receipt })
}

async fn check_source(
    network: &dyn DirectNetwork,
    message: MessageView<'_>,
    source: DestinationHash,
) -> SourceCheck {
    let Some(public_key) = network.destination_public_key(source).await else {
        return SourceCheck::Unknown;
    };
    let Ok(bound) = message.bind_source_identity(&public_key) else {
        return SourceCheck::Invalid;
    };
    let Ok(verified) = message.verify_signature(&bound) else {
        return SourceCheck::Invalid;
    };
    if verified
        .apply_stamp_policy(StampPolicy::NotRequired)
        .is_err()
    {
        return SourceCheck::Invalid;
    }
    mark_key_used(network, source).await;
    SourceCheck::Verified
}

fn normalized_wire(local: &[u8], carrier: InboundCarrier, packet: &[u8]) -> Vec<u8> {
    match carrier {
        InboundCarrier::Link => packet.to_vec(),
        InboundCarrier::Opportunistic => [local, packet].concat(),
    }
}
