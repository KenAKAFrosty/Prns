//! The network operations the direct service needs from a Prns node.

use std::future::Future;
use std::pin::Pin;
use std::vec::Vec;

use personal_rns::routing::links::LinkId;
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::IDENTITY_PUBLIC_KEY_LENGTH;

use crate::record::DirectSendFailure;

/// Boxed future returned by [`DirectNetwork`] methods.
pub type DirectNetworkFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Whether the node has a path to a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKnowledge {
    /// A path is known.
    Known,
    /// No path is known, or the node could not be asked.
    Unknown,
}

/// Proof that the recipient received one Link packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectDeliveryReceipt {
    /// Round trip from send to proof.
    pub rtt_millis: u64,
}

/// Why the node did not announce the local destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NetworkAnnounceFailure {
    /// The host's command lane was busy.
    #[error("the host is busy")]
    Busy,
    /// The host refused the announce.
    #[error("the host refused the announce")]
    Refused,
    /// The host stopped.
    #[error("the local node stopped")]
    LocalNodeStopped,
}

/// Network operations used by [`crate::DirectLxmfService`].
///
/// `PrnsDirectNetwork` (feature `tokio-host`) implements this over a Prns host.
/// Tests and other embeddings can supply their own implementation.
pub trait DirectNetwork: Send + Sync + 'static {
    /// Whether a path to `destination` is known.
    fn route(&self, destination: DestinationHash) -> DirectNetworkFuture<'_, RouteKnowledge>;

    /// Ask the network for a path to `destination` and wait for it.
    fn request_path(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), DirectSendFailure>>;

    /// Establish a Link whose responder proof authenticates `destination`.
    ///
    /// If the returned future is dropped before it completes, the implementation
    /// closes any Link that is established afterwards.
    fn establish_link(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<LinkId, DirectSendFailure>>;

    /// Send one packet on a Link from [`Self::establish_link`] and wait for its
    /// proof. The Link stays open.
    fn send_link_packet(
        &self,
        link: LinkId,
        packet: Vec<u8>,
    ) -> DirectNetworkFuture<'_, Result<DirectDeliveryReceipt, DirectSendFailure>>;

    /// Close a Link from [`Self::establish_link`]. Closing a Link that already
    /// closed does nothing.
    fn close_link(&self, link: LinkId) -> DirectNetworkFuture<'_, ()>;

    /// The public key of an authenticated announce from `destination`.
    fn destination_public_key(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Option<[u8; IDENTITY_PUBLIC_KEY_LENGTH]>>;

    /// Refresh the node's bounded retention of `destination`'s key after it was
    /// used. Must not request a path or announce. The service bounds the wait
    /// and ignores the result.
    fn mark_destination_used(&self, destination: DestinationHash) -> DirectNetworkFuture<'_, ()>;

    /// Announce the local `lxmf.delivery` destination.
    fn announce(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), NetworkAnnounceFailure>>;
}
