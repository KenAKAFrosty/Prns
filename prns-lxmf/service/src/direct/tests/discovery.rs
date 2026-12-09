use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use personal_rns::runtime::{Diagnostic, PrnsEvent};
use prns_lxmf_wire::AnnouncedStampCost;

use super::fake::FakeNetwork;
use super::{
    announce, compose, identity, link_event, Harness, INTERFACE, LIMITS, LOCAL_SECRET, WAIT,
};
use crate::direct::{
    CallbackOutcome, DirectLxmfService, DirectText, LocalLxmfIdentity, LxmfPeer,
    SendDirectTextOutcome, SendRefusal, DIRECT_JOB_CAPACITY,
};
use crate::health::{InboundRejection, LxmfHealthState};

fn peer_named(seed: u8, display_name: Option<&str>, stamp_cost: AnnouncedStampCost) -> LxmfPeer {
    let peer = identity(seed);
    LxmfPeer {
        destination: peer.destination(),
        identity: personal_rns::identity::PublicIdentityMaterial::from_bytes(peer.public_key())
            .identity_hash(),
        display_name: display_name.map(String::from),
        stamp_cost,
        hops: 2,
        source_interface: INTERFACE,
        age: Duration::ZERO,
    }
}

fn without_age(mut peers: Vec<LxmfPeer>) -> Vec<LxmfPeer> {
    for peer in &mut peers {
        peer.age = Duration::ZERO;
    }
    peers
}

#[tokio::test]
async fn every_authenticated_announce_creates_a_peer() {
    let harness = Harness::start(LIMITS).await;
    harness.learn_peer(&identity(2), b"Raw name").await;
    harness.learn_peer(&identity(3), b"\xc1").await;
    harness
        .learn_peer(&identity(4), b"\x94\xc4\x05 Ann\x00\xc0\x90\x01")
        .await;
    let mut peers = without_age(harness.service.snapshot().await.peers);
    peers.sort_by_key(|peer| *peer.destination.as_bytes());
    let mut expected = vec![
        peer_named(2, Some("Raw name"), AnnouncedStampCost::NotRequired),
        peer_named(3, None, AnnouncedStampCost::NotRequired),
        peer_named(4, Some("Ann"), AnnouncedStampCost::NotRequired),
    ];
    expected.sort_by_key(|peer| *peer.destination.as_bytes());
    assert_eq!(peers, expected);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn announce_heard_creates_a_peer_after_a_key_lookup() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    let other = identity(3);
    harness.network.learn_key(&peer);
    harness
        .network
        .learn_foreign_key(other.destination(), identity(4).public_key());
    for destination in [other.destination(), peer.destination()] {
        let heard = PrnsEvent::Diagnostic(Diagnostic::AnnounceHeard {
            destination,
            hops: 2,
            source_interface: INTERFACE,
            app_data: b"",
        });
        assert_eq!(
            harness.callbacks.on_prns_event(&heard),
            CallbackOutcome::Enqueued
        );
    }
    let snapshot = harness
        .wait_until(|snapshot| !snapshot.peers.is_empty())
        .await;
    assert_eq!(
        without_age(snapshot.peers),
        [peer_named(2, None, AnnouncedStampCost::NotRequired)]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn announce_from_a_foreign_identity_is_refused() {
    let harness = Harness::start(LIMITS).await;
    let mut observation = announce(&identity(2), b"");
    observation.announced_identity =
        personal_rns::identity::PublicIdentityMaterial::from_bytes(identity(3).public_key())
            .identity_hash();
    assert_eq!(
        harness.callbacks.on_accepted_announce(&observation),
        CallbackOutcome::InvalidDestinationAssociation
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn cleared_peers_stay_usable_as_recipients() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, b"").await;
    harness.service.clear_discovered_peers().await;
    assert!(harness.service.snapshot().await.peers.is_empty());
    assert!(matches!(
        harness
            .service
            .send_direct_text(crate::direct::DirectText {
                destination: peer.destination(),
                timestamp_unix_ms: 1,
                title: b"",
                content: b"still here",
            })
            .await,
        crate::direct::SendDirectTextOutcome::Delivered { .. }
    ));
    harness.service.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_recipient_the_node_already_knows_needs_no_announce() {
    let harness = Harness::start(LIMITS).await;
    let known = identity(2);
    let foreign = identity(3);
    harness.network.learn_key(&known);
    harness
        .network
        .learn_foreign_key(foreign.destination(), identity(4).public_key());
    let send = |destination| {
        harness.service.send_direct_text(DirectText {
            destination,
            timestamp_unix_ms: 1,
            title: b"",
            content: b"hi",
        })
    };
    assert!(matches!(
        send(known.destination()).await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    assert_eq!(
        send(foreign.destination()).await,
        SendDirectTextOutcome::Refused(SendRefusal::RecipientResolutionTimedOut)
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn full_lanes_count_what_they_drop() {
    let (pending, callbacks) =
        DirectLxmfService::prepare(LocalLxmfIdentity::from_secret_bytes(&LOCAL_SECRET), LIMITS)
            .unwrap();
    let peer = identity(2);
    let local = callbacks.local_destination;
    let packet = compose(&peer, local, 1_000, b"x");
    let mut expected = vec![CallbackOutcome::Enqueued; DIRECT_JOB_CAPACITY];
    expected.push(CallbackOutcome::LaneFull);
    let announces: Vec<_> = (0..=DIRECT_JOB_CAPACITY)
        .map(|_| callbacks.on_accepted_announce(&announce(&peer, b"")))
        .collect();
    let packets: Vec<_> = (0..=DIRECT_JOB_CAPACITY)
        .map(|_| callbacks.on_prns_event(&link_event(local, &packet)))
        .collect();
    assert_eq!([announces, packets], [expected.clone(), expected]);
    let service = pending.start(Arc::new(FakeNetwork::default())).unwrap();
    let health = tokio::time::timeout(WAIT, async {
        let mut refresh = service.subscribe();
        loop {
            let health = service.snapshot().await.health;
            if health.state == LxmfHealthState::Ready {
                return health;
            }
            refresh.changed().await.unwrap();
        }
    })
    .await
    .expect("the worker drains both lanes");
    assert_eq!(
        (health.rejections, health.dropped_announces),
        (BTreeMap::from([(InboundRejection::LaneFull, 1)]), 1)
    );
    service.stop().await.unwrap();
}
