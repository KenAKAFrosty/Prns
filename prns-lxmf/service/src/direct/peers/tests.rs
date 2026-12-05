use std::time::Duration;

use personal_rns::identity::IdentityHash;
use personal_rns::interfaces::InterfaceId;
use personal_rns::wire::DestinationHash;
use tokio::time::Instant;

use super::{
    AnnouncedIdentity, AuthenticatedPeer, ObserveOutcome, PeerCache, PeerJob,
    DISCOVERED_PEER_CAPACITY, DISCOVERED_PEER_MAX_AGE,
};

fn destination(id: u16) -> DestinationHash {
    let mut bytes = [0_u8; 16];
    bytes[..2].copy_from_slice(&id.to_be_bytes());
    DestinationHash::new(bytes)
}

fn observed(id: u16) -> AuthenticatedPeer {
    AuthenticatedPeer {
        job: PeerJob {
            destination: destination(id),
            identity: AnnouncedIdentity::Lookup,
            app_data: b"peer".to_vec(),
            hops: 3,
            source_interface: InterfaceId::new([7; 8]),
            observed_at: Instant::now(),
        },
        identity: IdentityHash::new([5; 16]),
    }
}

fn recorded(outcome: ObserveOutcome) -> bool {
    matches!(outcome, ObserveOutcome::Recorded)
}

#[tokio::test(start_paused = true)]
async fn discovery_is_bounded_and_evicts_the_oldest_observation() {
    let mut peers = PeerCache::default();
    for id in 0..256 {
        assert!(recorded(peers.observe(observed(id))));
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    assert_eq!(peers.discovered().len(), DISCOVERED_PEER_CAPACITY);
    assert!(recorded(peers.observe(observed(0))));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(recorded(peers.observe(observed(256))));
    assert_eq!(peers.discovered().len(), DISCOVERED_PEER_CAPACITY);
    assert!(peers.recipient(&destination(0)).is_some());
    assert!(peers.recipient(&destination(1)).is_none());
}

#[tokio::test(start_paused = true)]
async fn discovery_expires_by_age_and_a_repeat_resets_the_age() {
    let mut peers = PeerCache::default();
    assert!(recorded(peers.observe(observed(1))));
    tokio::time::advance(DISCOVERED_PEER_MAX_AGE - Duration::from_millis(1)).await;
    assert_eq!(
        peers.discovered()[0].age,
        DISCOVERED_PEER_MAX_AGE - Duration::from_millis(1)
    );
    assert!(recorded(peers.observe(observed(1))));
    assert_eq!(peers.discovered()[0].age, Duration::ZERO);
    tokio::time::advance(DISCOVERED_PEER_MAX_AGE).await;
    assert!(peers.discovered().is_empty());
    assert!(peers.recipient(&destination(1)).is_none());
}

#[tokio::test(start_paused = true)]
async fn clearing_hides_queued_history_but_keeps_recipients() {
    let mut peers = PeerCache::default();
    assert!(recorded(peers.observe(observed(1))));
    let queued_before_clear = observed(2);
    peers.clear_discovered();
    assert!(peers.discovered().is_empty());
    assert!(peers.recipient(&destination(1)).is_some());
    assert!(recorded(peers.observe(queued_before_clear)));
    assert!(peers.discovered().is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(recorded(peers.observe(observed(2))));
    assert_eq!(peers.discovered().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stale_queued_observation_never_replaces_a_newer_one() {
    let mut peers = PeerCache::default();
    let stale = observed(1);
    tokio::time::advance(Duration::from_millis(1)).await;
    let mut current = observed(1);
    current.job.hops = 1;
    assert!(recorded(peers.observe(current)));
    assert!(!recorded(peers.observe(stale)));
    assert_eq!(peers.discovered()[0].hops, 1);
}
