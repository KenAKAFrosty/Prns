//! What the in-memory and durable services share: peers, Links, outbound
//! preparation and the worker that drains the callback lanes.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::vec::Vec;

use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::{
    compose_basic_direct_lxmf, AnnouncedStampCost, BasicLxmf, BasicLxmfComposeError, LxmfMessageId,
    OutgoingFields, MAX_LINK_PACKET_WIRE_BYTES,
};
use tokio::sync::{mpsc, watch, Mutex};

use super::callbacks::{InboundJob, LxmfCallbacks, DIRECT_JOB_CAPACITY};
use super::history::MessageContent;
use super::identity::LocalLxmfIdentity;
use super::inbound;
use super::limits::DeliveryLimits;
use super::links::LinkPool;
use super::network::DirectNetwork;
use super::peers::{LxmfPeer, PeerCache, PeerJob, PeerResolver, Recipient, ResolvePeerFailure};
use super::{DirectText, SendRefusal};
use crate::health::{LaneHealth, LxmfHealthState};
use crate::record::{InboundReceipt, LxmfTimestamp};

const MIN_LINK_REAP_PERIOD: Duration = Duration::from_millis(1);

pub(crate) struct Shared {
    pub(crate) local_destination: DestinationHash,
    pub(crate) identity: LocalLxmfIdentity,
    pub(crate) network: Arc<dyn DirectNetwork>,
    pub(crate) peers: Mutex<PeerCache>,
    pub(crate) resolver: PeerResolver,
    pub(crate) links: LinkPool,
    pub(crate) limits: DeliveryLimits,
    pub(crate) health: Arc<LaneHealth>,
    pub(crate) refresh: watch::Sender<u64>,
}

impl Shared {
    pub(crate) fn new(
        identity: LocalLxmfIdentity,
        network: Arc<dyn DirectNetwork>,
        limits: DeliveryLimits,
        callbacks: &LxmfCallbacks,
        lane: Lane,
    ) -> (Arc<Self>, Jobs) {
        let shared = Arc::new(Self {
            local_destination: identity.destination(),
            identity,
            network,
            peers: Mutex::new(PeerCache::default()),
            resolver: PeerResolver::default(),
            links: LinkPool::default(),
            limits,
            health: Arc::clone(&callbacks.health),
            refresh: lane.refresh,
        });
        let jobs = Jobs {
            peers: lane.peer_jobs,
            inbound: lane.inbound_jobs,
        };
        (shared, jobs)
    }

    pub(crate) fn notify(&self) {
        self.health.notify();
    }
}

/// The receiving ends of the callback lanes, held until the service starts.
pub(crate) struct Lane {
    peer_jobs: mpsc::Receiver<PeerJob>,
    inbound_jobs: mpsc::Receiver<InboundJob>,
    refresh: watch::Sender<u64>,
}

impl Lane {
    pub(crate) fn new(local_destination: DestinationHash) -> (Self, LxmfCallbacks) {
        let (peer_jobs, peer_receiver) = mpsc::channel(DIRECT_JOB_CAPACITY);
        let (inbound_jobs, inbound_receiver) = mpsc::channel(DIRECT_JOB_CAPACITY);
        let (refresh, _receiver) = watch::channel(0_u64);
        let callbacks = LxmfCallbacks {
            local_destination,
            peer_jobs,
            inbound_jobs,
            health: Arc::new(LaneHealth::new(refresh.clone())),
        };
        let lane = Self {
            peer_jobs: peer_receiver,
            inbound_jobs: inbound_receiver,
            refresh,
        };
        (lane, callbacks)
    }
}

pub(crate) struct Jobs {
    peers: mpsc::Receiver<PeerJob>,
    inbound: mpsc::Receiver<InboundJob>,
}

impl Jobs {
    /// Clear `Degraded` once both lanes have room again.
    fn recover_when_drained(&self, shared: &Shared) {
        if self.inbound.capacity() > 0 && self.peers.capacity() > 0 {
            shared.health.recover();
        }
    }
}

/// A parsed message whose signature is valid or whose sender is unknown.
pub(crate) struct VerifiedInbound {
    pub(crate) content: MessageContent,
    pub(crate) receipt: InboundReceipt,
}

/// A signed message ready to store and send.
pub(crate) struct PreparedOutbound {
    pub(crate) message_id: LxmfMessageId,
    pub(crate) exact_wire: Vec<u8>,
}

impl PreparedOutbound {
    pub(crate) fn into_content(self, shared: &Shared, text: DirectText<'_>) -> MessageContent {
        MessageContent {
            message_id: self.message_id,
            source: shared.local_destination,
            destination: text.destination,
            timestamp: LxmfTimestamp::UnixMillis(text.timestamp_unix_ms),
            title: text.title.to_vec(),
            content: text.content.to_vec(),
            exact_wire: self.exact_wire,
        }
    }
}

/// Resolve the recipient, refuse what cannot be sent, and sign the message.
pub(crate) async fn prepare_outbound(
    shared: &Shared,
    shutdown: watch::Receiver<bool>,
    text: DirectText<'_>,
) -> Result<PreparedOutbound, SendRefusal> {
    if shared.health.state() == LxmfHealthState::Stopped {
        return Err(SendRefusal::LocalNodeStopped);
    }
    if text.destination == shared.local_destination {
        return Err(SendRefusal::RecipientIsLocal);
    }
    let recipient = shared
        .resolver
        .resolve(
            text.destination,
            &shared.peers,
            shared.network.as_ref(),
            shared.refresh.subscribe(),
            shutdown,
        )
        .await
        .map_err(|failure| match failure {
            ResolvePeerFailure::TimedOut => SendRefusal::RecipientResolutionTimedOut,
            ResolvePeerFailure::Stopped => SendRefusal::LocalNodeStopped,
            ResolvePeerFailure::Refused => SendRefusal::PathRequestRefused,
            ResolvePeerFailure::Busy => SendRefusal::Busy,
        })?;
    match recipient {
        Recipient::Announced(LxmfPeer {
            stamp_cost: AnnouncedStampCost::Required(cost),
            ..
        }) => {
            return Err(SendRefusal::RecipientRequiresStamp { cost });
        }
        Recipient::Announced(LxmfPeer {
            stamp_cost: AnnouncedStampCost::NotRequired | AnnouncedStampCost::Unreadable,
            ..
        })
        | Recipient::KeyKnown => {}
    }
    let mut output = [0_u8; MAX_LINK_PACKET_WIRE_BYTES];
    let prepared = compose_basic_direct_lxmf(
        &BasicLxmf {
            destination: *text.destination.as_bytes(),
            source: *shared.local_destination.as_bytes(),
            timestamp_unix_ms: text.timestamp_unix_ms,
            title: text.title,
            content: text.content,
            fields: OutgoingFields::Empty,
        },
        &shared.identity,
        &mut output,
    )
    .map_err(|error| match error {
        BasicLxmfComposeError::NeedsResource { wire_bytes } => {
            SendRefusal::NeedsResource { wire_bytes }
        }
        other => SendRefusal::InvalidMessage(other),
    })?;
    Ok(PreparedOutbound {
        message_id: prepared.message_id(),
        exact_wire: output[..prepared.wire_len()].to_vec(),
    })
}

/// Drain both callback lanes and close idle Links until shutdown. `admit`
/// stores each message that passed verification.
pub(crate) async fn run_worker<F, Fut>(
    shared: Arc<Shared>,
    mut jobs: Jobs,
    mut shutdown: watch::Receiver<bool>,
    mut admit: F,
) where
    F: FnMut(VerifiedInbound) -> Fut + Send,
    Fut: Future<Output = ()> + Send,
{
    let mut reap =
        tokio::time::interval((shared.limits.link_idle_timeout / 2).max(MIN_LINK_REAP_PERIOD));
    reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            job = jobs.inbound.recv() => {
                let Some(job) = job else {
                    shared.health.stop();
                    return;
                };
                if let Some(verified) = inbound::process_inbound(&shared, job).await {
                    admit(verified).await;
                }
                jobs.recover_when_drained(&shared);
            }
            job = jobs.peers.recv() => {
                let Some(job) = job else {
                    shared.health.stop();
                    return;
                };
                inbound::process_peer(&shared, job).await;
                jobs.recover_when_drained(&shared);
            }
            _ = reap.tick() => {
                for link in shared.links.take_idle(shared.limits.link_idle_timeout) {
                    shared.network.close_link(link).await;
                }
            }
        }
    }
}
