use std::collections::BTreeMap;

use prns_lxmf_wire::{
    LxmfMessageId, MessageView, WireErrorKind, WireLimits, DESTINATION_HASH_LENGTH,
};

use super::{compose, identity, link_event, single_event, Harness, INTERFACE, LIMITS};
use crate::direct::{CallbackOutcome, DeleteMessageOutcome};
use crate::health::{InboundRejection, LxmfHealthState};
use crate::record::{
    InboundCarrier, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfDirection, LxmfMessage,
    LxmfTimestamp, LxmfVerification,
};

const PARSE_LIMITS: WireLimits = WireLimits {
    max_wire_bytes: 512,
    max_value_bytes: 512,
    max_container_items: 16,
    max_total_values: 64,
    max_scan_steps: 1_024,
    max_nesting_depth: 8,
};
const PROOF_OF_WORK_STAMP: [u8; 34] = {
    let mut stamp = [0x5a; 34];
    stamp[0] = 0xc4;
    stamp[1] = 32;
    stamp
};

fn message_id(wire: &[u8]) -> LxmfMessageId {
    MessageView::parse_complete(wire, PARSE_LIMITS)
        .unwrap()
        .message_id()
}

fn received(
    id: u64,
    wire: Vec<u8>,
    content: &[u8],
    verification: LxmfVerification,
    carrier: InboundCarrier,
) -> LxmfMessage {
    let view = MessageView::parse_complete(&wire, PARSE_LIMITS).unwrap();
    LxmfMessage {
        local_record_id: LocalRecordId::new(id),
        message_id: view.message_id(),
        source: personal_rns::wire::DestinationHash::new(*view.source_hash()),
        destination: personal_rns::wire::DestinationHash::new(*view.destination_hash()),
        timestamp: LxmfTimestamp::from_seconds(view.payload().timestamp()),
        title: b"t".to_vec(),
        content: content.to_vec(),
        exact_wire: wire,
        delivery: LxmfDelivery::Received(InboundReceipt {
            verification,
            carrier,
            source_interface: INTERFACE,
        }),
    }
}

fn with_stamp(wire: &[u8]) -> Vec<u8> {
    let mut stamped = wire.to_vec();
    let payload = prns_lxmf_wire::WIRE_HEADER_LENGTH;
    stamped[payload] = 0x95;
    stamped.extend_from_slice(&PROOF_OF_WORK_STAMP);
    stamped
}

#[tokio::test]
async fn link_and_opportunistic_messages_are_retained_with_their_carrier() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.network.learn_key(&peer);
    let by_link = compose(&peer, harness.local(), 1_000, b"link");
    let by_packet = compose(&peer, harness.local(), 2_000, b"packet");
    assert_eq!(
        [
            harness
                .callbacks
                .on_prns_event(&link_event(harness.local(), &by_link)),
            harness.callbacks.on_prns_event(&single_event(
                harness.local(),
                &by_packet[DESTINATION_HASH_LENGTH..]
            )),
        ],
        [CallbackOutcome::Enqueued, CallbackOutcome::Enqueued]
    );
    let snapshot = harness
        .wait_until(|snapshot| snapshot.messages.len() == 2)
        .await;
    assert_eq!(
        snapshot.messages,
        [
            received(
                1,
                by_link,
                b"link",
                LxmfVerification::Verified,
                InboundCarrier::Link
            ),
            received(
                2,
                by_packet,
                b"packet",
                LxmfVerification::Verified,
                InboundCarrier::Opportunistic
            ),
        ]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn stamped_message_is_accepted_when_no_stamp_is_required() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.network.learn_key(&peer);
    let plain = compose(&peer, harness.local(), 1_000, b"stamped");
    let stamped = with_stamp(&plain);
    assert_eq!(message_id(&stamped), message_id(&plain));
    harness
        .callbacks
        .on_prns_event(&link_event(harness.local(), &stamped));
    let snapshot = harness
        .wait_until(|snapshot| snapshot.messages.len() == 1)
        .await;
    assert_eq!(
        snapshot.messages,
        [received(
            1,
            stamped,
            b"stamped",
            LxmfVerification::Verified,
            InboundCarrier::Link
        )]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn rejected_messages_are_counted_by_reason() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    let impostor = identity(3);
    harness
        .network
        .learn_foreign_key(peer.destination(), impostor.public_key());
    let forged = compose(&peer, harness.local(), 1_000, b"forged");
    let mut truncated = compose(&peer, harness.local(), 1_000, b"cut");
    truncated.truncate(truncated.len() - 3);
    let oversized = [0_u8; 600];
    for packet in [&forged[..], &truncated[..], &oversized[..]] {
        harness
            .callbacks
            .on_prns_event(&link_event(harness.local(), packet));
    }
    let snapshot = harness
        .wait_until(|snapshot| snapshot.health.rejections.len() == 3)
        .await;
    assert_eq!(
        snapshot.health.rejections,
        BTreeMap::from([
            (InboundRejection::Malformed(WireErrorKind::Truncated), 1),
            (InboundRejection::InvalidSignature, 1),
            (InboundRejection::Oversized, 1),
        ])
    );
    assert_eq!(snapshot.health.state, LxmfHealthState::Ready);
    assert!(snapshot.messages.is_empty());
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn unknown_senders_have_their_own_quota() {
    let harness = Harness::start(LIMITS).await;
    let known = identity(2);
    harness.network.learn_key(&known);
    for seed in 10..13 {
        let stranger = identity(seed);
        let wire = compose(&stranger, harness.local(), 1_000, b"who");
        harness
            .callbacks
            .on_prns_event(&link_event(harness.local(), &wire));
    }
    let wire = compose(&known, harness.local(), 1_000, b"friend");
    harness
        .callbacks
        .on_prns_event(&link_event(harness.local(), &wire));
    let snapshot = harness
        .wait_until(|snapshot| snapshot.messages.len() == 3)
        .await;
    assert_eq!(
        snapshot.health.rejections,
        BTreeMap::from([(InboundRejection::UnverifiedHistoryFull, 1)])
    );
    assert_eq!(snapshot.messages[2].content, b"friend");
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn verified_copy_replaces_an_unverified_record() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    let wire = compose(&peer, harness.local(), 1_000, b"later");
    harness
        .callbacks
        .on_prns_event(&link_event(harness.local(), &wire));
    let first = harness
        .wait_until(|snapshot| snapshot.messages.len() == 1)
        .await;
    assert_eq!(
        first.messages,
        [received(
            1,
            wire.clone(),
            b"later",
            LxmfVerification::SourceUnknown,
            InboundCarrier::Link
        )]
    );
    harness.network.learn_key(&peer);
    harness
        .callbacks
        .on_prns_event(&link_event(harness.local(), &wire));
    let verified = received(
        1,
        wire,
        b"later",
        LxmfVerification::Verified,
        InboundCarrier::Link,
    );
    let second = harness
        .wait_until(|snapshot| snapshot.messages == [verified.clone()])
        .await;
    assert_eq!(second.messages.len(), 1);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn deleted_and_pruned_messages_stay_gone() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.network.learn_key(&peer);
    let wires: Vec<_> = (1..=3)
        .map(|timestamp| compose(&peer, harness.local(), timestamp, b"m"))
        .collect();
    for wire in &wires {
        harness
            .callbacks
            .on_prns_event(&link_event(harness.local(), wire));
    }
    harness
        .wait_until(|snapshot| snapshot.messages.len() == 3)
        .await;
    assert_eq!(
        [
            harness.service.delete_message(LocalRecordId::new(1)).await,
            harness.service.delete_message(LocalRecordId::new(1)).await,
        ],
        [
            DeleteMessageOutcome::Deleted,
            DeleteMessageOutcome::NotFound
        ]
    );
    assert_eq!(
        harness
            .service
            .prune_messages(LxmfDirection::Inbound, 1)
            .await,
        1
    );
    for wire in &wires {
        harness
            .callbacks
            .on_prns_event(&link_event(harness.local(), wire));
    }
    let marker = compose(&peer, harness.local(), 4, b"after");
    harness
        .callbacks
        .on_prns_event(&link_event(harness.local(), &marker));
    let snapshot = harness
        .wait_until(|snapshot| {
            snapshot
                .messages
                .iter()
                .any(|message| message.content == b"after")
        })
        .await;
    assert_eq!(
        snapshot
            .messages
            .iter()
            .map(|message| message.local_record_id.get())
            .collect::<Vec<_>>(),
        [3, 4]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn packets_for_other_destinations_are_ignored() {
    let harness = Harness::start(LIMITS).await;
    let other = identity(9).destination();
    let wire = compose(&identity(2), other, 1, b"not ours");
    assert_eq!(
        [
            harness.callbacks.on_prns_event(&link_event(other, &wire)),
            harness.callbacks.on_prns_event(&single_event(other, &wire)),
        ],
        [CallbackOutcome::Ignored, CallbackOutcome::Ignored]
    );
    harness.service.stop().await.unwrap();
}
