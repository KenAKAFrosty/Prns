//! Peers learned from authenticated `lxmf.delivery` announces, and recipient lookup.
//!
//! The cache is a discovery list and the only source of a recipient's announced
//! stamp cost: the base host does not retain announce app data. Signature keys
//! always come from the node, so a recipient the node already knows needs no
//! announce.

use std::collections::{BTreeMap, BTreeSet};
use std::string::String;
use std::time::Duration;
use std::vec::Vec;

use personal_rns::identity::IdentityHash;
use personal_rns::interfaces::InterfaceId;
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::{
    normalize_lxmf_display_name, parse_lxmf_announce, AnnouncedDisplayName, AnnouncedStampCost,
};
use tokio::sync::{watch, Mutex, Semaphore};
use tokio::time::Instant;

use super::callbacks::is_lxmf_delivery_key;
use super::network::DirectNetwork;
use crate::record::DirectSendFailure;

/// Peers kept for discovery and recipient lookup.
pub const DISCOVERED_PEER_CAPACITY: usize = 256;
/// A peer not heard from for this long is forgotten.
pub const DISCOVERED_PEER_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a send waits for an unknown recipient to announce after a path request.
pub const RECIPIENT_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest display name kept, in bytes.
pub const MAX_DISPLAY_NAME_BYTES: usize = 255;

type DestinationKey = [u8; prns_lxmf_wire::DESTINATION_HASH_LENGTH];

const MAX_PENDING_RECIPIENT_LOOKUPS: usize = 8;
const NON_LXMF_DESTINATION_MEMORY: usize = 1_024;

/// One peer that announced an `lxmf.delivery` destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxmfPeer {
    /// The peer's `lxmf.delivery` destination.
    pub destination: DestinationHash,
    /// The identity that signed the announce.
    pub identity: IdentityHash,
    /// Display name, when the announce carries a readable one.
    pub display_name: Option<String>,
    /// Stamp cost the peer asks senders to pay.
    pub stamp_cost: AnnouncedStampCost,
    /// Hops to the peer when the announce arrived.
    pub hops: u8,
    /// Interface the announce arrived on.
    pub source_interface: InterfaceId,
    /// Time since the announce arrived, when this snapshot was taken.
    pub age: Duration,
}

/// Whether the announcing identity came with the observation.
pub(crate) enum AnnouncedIdentity {
    /// The node's accepted-announce observer supplied it.
    Known(IdentityHash),
    /// Only the destination is known; ask the node for its key.
    Lookup,
}

pub(crate) struct PeerJob {
    pub(crate) destination: DestinationHash,
    pub(crate) identity: AnnouncedIdentity,
    pub(crate) app_data: Vec<u8>,
    pub(crate) hops: u8,
    pub(crate) source_interface: InterfaceId,
    pub(crate) observed_at: Instant,
}

/// A [`PeerJob`] whose identity is known to own its `lxmf.delivery` destination.
pub(crate) struct AuthenticatedPeer {
    pub(crate) job: PeerJob,
    pub(crate) identity: IdentityHash,
}

enum Visibility {
    Discovered,
    Cleared,
}

struct Observation {
    peer: LxmfPeer,
    received: Instant,
    visibility: Visibility,
}

impl Observation {
    fn project(&self, now: Instant) -> LxmfPeer {
        LxmfPeer {
            age: now.saturating_duration_since(self.received),
            ..self.peer.clone()
        }
    }
}

pub(crate) enum ObserveOutcome {
    Recorded,
    Stale,
}

#[derive(Default)]
pub(crate) struct PeerCache {
    observations: BTreeMap<DestinationKey, Observation>,
    cleared_at: Option<Instant>,
    non_lxmf: BTreeSet<DestinationKey>,
}

impl PeerCache {
    fn expire(&mut self, now: Instant) {
        self.observations.retain(|_, observation| {
            now.saturating_duration_since(observation.received) < DISCOVERED_PEER_MAX_AGE
        });
    }

    pub(crate) fn known_identity(&self, destination: &DestinationHash) -> Option<IdentityHash> {
        self.observations
            .get(destination.as_bytes())
            .map(|observation| observation.peer.identity)
    }

    pub(crate) fn is_known_non_lxmf(&self, destination: &DestinationHash) -> bool {
        self.non_lxmf.contains(destination.as_bytes())
    }

    pub(crate) fn remember_non_lxmf(&mut self, destination: DestinationHash) {
        if self.non_lxmf.len() >= NON_LXMF_DESTINATION_MEMORY {
            self.non_lxmf.clear();
        }
        self.non_lxmf.insert(*destination.as_bytes());
    }

    pub(crate) fn observe(&mut self, announced: AuthenticatedPeer) -> ObserveOutcome {
        let AuthenticatedPeer { job, identity } = announced;
        let now = Instant::now();
        self.expire(now);
        if now.saturating_duration_since(job.observed_at) >= DISCOVERED_PEER_MAX_AGE {
            return ObserveOutcome::Stale;
        }
        if self
            .observations
            .get(job.destination.as_bytes())
            .is_some_and(|current| current.received > job.observed_at)
        {
            return ObserveOutcome::Stale;
        }
        if !self.observations.contains_key(job.destination.as_bytes())
            && self.observations.len() >= DISCOVERED_PEER_CAPACITY
        {
            let oldest = self
                .observations
                .iter()
                .min_by_key(|(destination, observation)| (observation.received, **destination))
                .map(|(destination, _)| *destination);
            if let Some(oldest) = oldest {
                self.observations.remove(&oldest);
            }
        }
        let announce = parse_lxmf_announce(&job.app_data, MAX_DISPLAY_NAME_BYTES);
        let visibility = match self.cleared_at {
            Some(cleared) if job.observed_at <= cleared => Visibility::Cleared,
            Some(_) | None => Visibility::Discovered,
        };
        self.observations.insert(
            *job.destination.as_bytes(),
            Observation {
                peer: LxmfPeer {
                    destination: job.destination,
                    identity,
                    display_name: display_name(announce.display_name),
                    stamp_cost: announce.stamp_cost,
                    hops: job.hops,
                    source_interface: job.source_interface,
                    age: Duration::ZERO,
                },
                received: job.observed_at,
                visibility,
            },
        );
        ObserveOutcome::Recorded
    }

    pub(crate) fn discovered(&mut self) -> Vec<LxmfPeer> {
        let now = Instant::now();
        self.expire(now);
        self.observations
            .values()
            .filter(|observation| matches!(observation.visibility, Visibility::Discovered))
            .map(|observation| observation.project(now))
            .collect()
    }

    pub(crate) fn recipient(&mut self, destination: &DestinationHash) -> Option<LxmfPeer> {
        let now = Instant::now();
        self.expire(now);
        self.observations
            .get(destination.as_bytes())
            .map(|observation| observation.project(now))
    }

    pub(crate) fn clear_discovered(&mut self) {
        self.cleared_at = Some(Instant::now());
        for observation in self.observations.values_mut() {
            observation.visibility = Visibility::Cleared;
        }
    }
}

fn display_name(announced: AnnouncedDisplayName<'_>) -> Option<String> {
    let mut normalized = [0_u8; MAX_DISPLAY_NAME_BYTES];
    match announced {
        AnnouncedDisplayName::Raw(name) => Some(String::from(name)),
        AnnouncedDisplayName::Structured(name) => {
            normalize_lxmf_display_name(name, &mut normalized)
                .ok()
                .map(String::from)
        }
        AnnouncedDisplayName::Absent | AnnouncedDisplayName::Unreadable => None,
    }
}

/// What a send knows about its recipient.
pub(crate) enum Recipient {
    /// The peer list has the recipient's announce.
    Announced(LxmfPeer),
    /// The node holds the recipient's `lxmf.delivery` key, but this service has
    /// not seen its announce, so its stamp cost is unknown.
    KeyKnown,
}

pub(crate) enum ResolvePeerFailure {
    TimedOut,
    Stopped,
    Refused,
    Busy,
}

pub(crate) struct PeerResolver {
    slots: Semaphore,
}

impl Default for PeerResolver {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(MAX_PENDING_RECIPIENT_LOOKUPS),
        }
    }
}

impl PeerResolver {
    /// Find a recipient's announce or the node's key for it, requesting a path
    /// when neither is known. A path request always goes out on the network,
    /// even for a known path, so it is the last resort. Nothing is composed or
    /// sent here, so dropping this future is harmless.
    pub(crate) async fn resolve(
        &self,
        destination: DestinationHash,
        peers: &Mutex<PeerCache>,
        network: &dyn DirectNetwork,
        mut refresh: watch::Receiver<u64>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Recipient, ResolvePeerFailure> {
        if *shutdown.borrow() {
            return Err(ResolvePeerFailure::Stopped);
        }
        let cached = peers.lock().await.recipient(&destination);
        if let Some(peer) = cached {
            return Ok(Recipient::Announced(peer));
        }
        if network
            .destination_public_key(destination)
            .await
            .is_some_and(|key| is_lxmf_delivery_key(&destination, &key))
        {
            return Ok(Recipient::KeyKnown);
        }
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| ResolvePeerFailure::Busy)?;
        let lookup = async {
            network
                .request_path(destination)
                .await
                .map_err(|failure| match failure {
                    DirectSendFailure::LocalNodeStopped => ResolvePeerFailure::Stopped,
                    DirectSendFailure::Busy => ResolvePeerFailure::Busy,
                    DirectSendFailure::HostRefused => ResolvePeerFailure::Refused,
                    DirectSendFailure::NoRoute
                    | DirectSendFailure::LinkFailed
                    | DirectSendFailure::DeliveryTimedOut => ResolvePeerFailure::TimedOut,
                })?;
            loop {
                let observed = peers.lock().await.recipient(&destination);
                if let Some(peer) = observed {
                    return Ok(Recipient::Announced(peer));
                }
                refresh
                    .changed()
                    .await
                    .map_err(|_| ResolvePeerFailure::Stopped)?;
            }
        };
        tokio::select! {
            biased;
            _ = shutdown.changed() => Err(ResolvePeerFailure::Stopped),
            result = tokio::time::timeout(RECIPIENT_RESOLUTION_TIMEOUT, lookup) => {
                result.unwrap_or(Err(ResolvePeerFailure::TimedOut))
            }
        }
    }
}

#[cfg(test)]
mod tests;
