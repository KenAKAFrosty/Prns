//! Direct LXMF delivery over one Link packet per message.

mod callbacks;
mod engine;
mod history;
#[cfg(feature = "tokio-host")]
mod host;
mod identity;
mod inbound;
mod lifecycle;
mod limits;
mod links;
mod network;
mod outbound;
mod peers;

use std::sync::{Arc, Weak};
use std::time::Duration;
use std::vec::Vec;

use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::BasicLxmfComposeError;
use tokio::sync::{oneshot, watch, Mutex};
use tokio::time::Instant;

use crate::health::{LxmfHealth, LxmfHealthState};
use crate::record::{DirectSendFailure, LocalRecordId, LxmfDelivery, LxmfDirection, LxmfMessage};
use history::{History, InboundAdmission, OutboundAdmission};

pub use callbacks::{
    CallbackOutcome, LxmfCallbacks, DIRECT_JOB_CAPACITY, MAX_ANNOUNCE_APP_DATA_BYTES,
};
pub(crate) use engine::{prepare_outbound, run_worker, Lane, Shared, VerifiedInbound};
pub use history::DeleteMessageOutcome;
#[cfg(feature = "tokio-host")]
pub use host::{
    prepare_host_lxmf_destination, prepare_local_lxmf_destination, LxmfDestinationError,
    PrnsDirectNetwork,
};
pub use identity::LocalLxmfIdentity;
#[cfg(feature = "redb-mailbox")]
pub(crate) use inbound::WIRE_LIMITS;
pub use lifecycle::DirectServiceStopError;
pub(crate) use lifecycle::Lifecycle;
pub use limits::{
    DeliveryLimits, DirectLimit, DirectLimits, DirectLimitsError, HistoryLimits,
    PYTHON_DELIVERY_ATTEMPTS, PYTHON_DELIVERY_RETRY_WAIT, PYTHON_LINK_IDLE_TIMEOUT,
};
pub use network::{
    DirectDeliveryReceipt, DirectNetwork, DirectNetworkFuture, NetworkAnnounceFailure,
    RouteKnowledge,
};
#[cfg(feature = "redb-mailbox")]
pub(crate) use outbound::deliver;
pub use peers::{
    LxmfPeer, DISCOVERED_PEER_CAPACITY, DISCOVERED_PEER_MAX_AGE, MAX_DISPLAY_NAME_BYTES,
    RECIPIENT_RESOLUTION_TIMEOUT,
};

/// Longest [`DirectLxmfService::stop`] waits for service tasks.
pub const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// One text message to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectText<'a> {
    /// Recipient `lxmf.delivery` destination.
    pub destination: DestinationHash,
    /// Send time in milliseconds since the Unix epoch.
    pub timestamp_unix_ms: u64,
    /// Title bytes.
    pub title: &'a [u8],
    /// Content bytes.
    pub content: &'a [u8],
}

/// Why a message was refused before anything was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendRefusal {
    /// The message does not fit one Link packet; Resources are not supported.
    NeedsResource {
        /// Size of the complete message.
        wire_bytes: usize,
    },
    /// The message could not be composed.
    InvalidMessage(BasicLxmfComposeError),
    /// The recipient's announce asks for a stamp, which this crate does not generate.
    RecipientRequiresStamp {
        /// The announced cost.
        cost: u64,
    },
    /// The recipient is the local destination.
    RecipientIsLocal,
    /// The recipient did not announce before [`RECIPIENT_RESOLUTION_TIMEOUT`].
    RecipientResolutionTimedOut,
    /// The host refused the path request.
    PathRequestRefused,
    /// Too many sends or recipient lookups are in flight.
    Busy,
    /// The service or the node stopped.
    LocalNodeStopped,
}

/// Result of [`DirectLxmfService::send_direct_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDirectTextOutcome {
    /// The recipient proved receipt.
    Delivered {
        /// The retained record.
        local_record_id: LocalRecordId,
    },
    /// The message was retained, and every attempt failed.
    Failed {
        /// The retained record.
        local_record_id: LocalRecordId,
        /// The last failure.
        failure: DirectSendFailure,
    },
    /// The outbound quota or byte budget is used up; delete or prune records.
    HistoryFull,
    /// Nothing was stored.
    Refused(SendRefusal),
}

/// Why the service did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DirectServiceStartError {
    /// The limits are unusable.
    #[error(transparent)]
    InvalidLimits(#[from] DirectLimitsError),
    /// `start` was called outside a Tokio runtime.
    #[error("no Tokio runtime is running")]
    NoTokioRuntime,
}

/// A consistent view of peers, messages and health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxmfSnapshot {
    /// Peers announced since the last [`DirectLxmfService::clear_discovered_peers`].
    pub peers: Vec<LxmfPeer>,
    /// Retained messages in admission order.
    pub messages: Vec<LxmfMessage>,
    /// Health.
    pub health: LxmfHealth,
}

/// A service whose callbacks exist but whose worker has not started.
///
/// Install the callbacks while building the node, then start this with a
/// network adapter over that node.
pub struct PendingDirectLxmfService {
    limits: DirectLimits,
    identity: LocalLxmfIdentity,
    callbacks: LxmfCallbacks,
    lane: Lane,
}

impl PendingDirectLxmfService {
    /// Start the worker on the current Tokio runtime.
    pub fn start(
        self,
        network: Arc<dyn DirectNetwork>,
    ) -> Result<DirectLxmfService, DirectServiceStartError> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| DirectServiceStartError::NoTokioRuntime)?;
        let Self {
            limits,
            identity,
            callbacks,
            lane,
        } = self;
        let (shared, jobs) = Shared::new(identity, network, limits.delivery, &callbacks, lane);
        let history = Arc::new(Mutex::new(History::new(limits.history)));
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let admit = {
            let shared = Arc::clone(&shared);
            let history = Arc::clone(&history);
            move |verified: VerifiedInbound| {
                let shared = Arc::clone(&shared);
                let history = Arc::clone(&history);
                async move {
                    let admission = history
                        .lock()
                        .await
                        .admit_inbound(verified.content, verified.receipt);
                    match admission {
                        InboundAdmission::Admitted | InboundAdmission::VerifiedReplacement => {
                            shared.notify();
                        }
                        InboundAdmission::Duplicate => {}
                        InboundAdmission::Rejected(reason) => shared.health.reject(reason),
                    }
                }
            }
        };
        let worker = runtime.spawn(run_worker(
            Arc::clone(&shared),
            jobs,
            shutdown_receiver,
            admit,
        ));
        Ok(DirectLxmfService {
            shared,
            history,
            callbacks,
            lifecycle: Arc::new(Lifecycle::new(shutdown, vec![worker])),
        })
    }
}

/// Sends and receives direct LXMF messages for one local identity.
///
/// Records live in memory for this service generation only.
#[derive(Clone)]
pub struct DirectLxmfService {
    shared: Arc<Shared>,
    history: Arc<Mutex<History>>,
    callbacks: LxmfCallbacks,
    lifecycle: Arc<Lifecycle>,
}

impl DirectLxmfService {
    /// Create the callbacks before the node exists.
    pub fn prepare(
        identity: LocalLxmfIdentity,
        limits: DirectLimits,
    ) -> Result<(PendingDirectLxmfService, LxmfCallbacks), DirectServiceStartError> {
        limits.validate()?;
        let (lane, callbacks) = Lane::new(identity.destination());
        let pending = PendingDirectLxmfService {
            limits,
            identity,
            callbacks: callbacks.clone(),
            lane,
        };
        Ok((pending, callbacks))
    }

    /// The callbacks to install in the node.
    #[must_use]
    pub fn callbacks(&self) -> LxmfCallbacks {
        self.callbacks.clone()
    }

    /// The local `lxmf.delivery` destination.
    #[must_use]
    pub fn local_destination(&self) -> DestinationHash {
        self.shared.local_destination
    }

    /// A receiver that changes whenever a snapshot may differ.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.refresh.subscribe()
    }

    /// Peers, messages and health.
    pub async fn snapshot(&self) -> LxmfSnapshot {
        let messages = self.history.lock().await.messages();
        LxmfSnapshot {
            peers: self.shared.peers.lock().await.discovered(),
            messages,
            health: self.shared.health.snapshot(),
        }
    }

    /// Hide current peers from snapshots. They stay usable as recipients.
    pub async fn clear_discovered_peers(&self) {
        self.shared.peers.lock().await.clear_discovered();
        self.shared.notify();
    }

    /// Delete one settled record.
    pub async fn delete_message(&self, local_record_id: LocalRecordId) -> DeleteMessageOutcome {
        let outcome = self.history.lock().await.delete(local_record_id);
        if outcome == DeleteMessageOutcome::Deleted {
            self.shared.notify();
        }
        outcome
    }

    /// Delete the oldest settled records of one direction until at most `keep` remain.
    /// Returns how many were deleted.
    pub async fn prune_messages(&self, direction: LxmfDirection, keep: usize) -> usize {
        let pruned = self.history.lock().await.prune(direction, keep);
        if pruned > 0 {
            self.shared.notify();
        }
        pruned
    }

    /// Announce the local destination.
    pub async fn announce(&self) -> Result<(), NetworkAnnounceFailure> {
        self.shared
            .network
            .announce(self.shared.local_destination)
            .await
    }

    /// Compose a message, retain it as `Sending`, and deliver it.
    ///
    /// Returns once the message is delivered or every attempt failed. Dropping
    /// the returned future does not cancel delivery.
    pub async fn send_direct_text(&self, text: DirectText<'_>) -> SendDirectTextOutcome {
        let prepared =
            match prepare_outbound(&self.shared, self.lifecycle.shutdown.subscribe(), text).await {
                Ok(prepared) => prepared,
                Err(refusal) => return SendDirectTextOutcome::Refused(refusal),
            };
        let admission = self.lifecycle.admission.lock().await;
        if self.shared.health.state() == LxmfHealthState::Stopped {
            return SendDirectTextOutcome::Refused(SendRefusal::LocalNodeStopped);
        }
        if self.lifecycle.attempts().len() >= self.shared.limits.max_active_sends {
            return SendDirectTextOutcome::Refused(SendRefusal::Busy);
        }
        let exact_wire = prepared.exact_wire.clone();
        let admitted = self
            .history
            .lock()
            .await
            .admit_outbound(prepared.into_content(&self.shared, text));
        let local_record_id = match admitted {
            OutboundAdmission::Admitted(id) => id,
            OutboundAdmission::HistoryFull => return SendDirectTextOutcome::HistoryFull,
        };
        self.shared.notify();
        let completed = self.spawn_attempt(local_record_id, text.destination, exact_wire);
        drop(admission);
        if let Ok(outcome) = completed.await {
            return outcome;
        }
        let attempt = self.lifecycle.attempts().remove(&local_record_id);
        if let Some(attempt) = attempt {
            self.lifecycle.observe_join(attempt.await);
        }
        SendDirectTextOutcome::Failed {
            local_record_id,
            failure: DirectSendFailure::LocalNodeStopped,
        }
    }

    fn spawn_attempt(
        &self,
        local_record_id: LocalRecordId,
        destination: DestinationHash,
        exact_wire: Vec<u8>,
    ) -> oneshot::Receiver<SendDirectTextOutcome> {
        let mut attempts = self.lifecycle.attempts();
        let shared = Arc::clone(&self.shared);
        let history = Arc::clone(&self.history);
        let lifecycle: Weak<Lifecycle> = Arc::downgrade(&self.lifecycle);
        let (completion, completed) = oneshot::channel();
        let attempt = tokio::spawn(async move {
            let result = outbound::deliver(&shared, destination, &exact_wire).await;
            let (delivery, outcome) = match result {
                Ok(_receipt) => (
                    LxmfDelivery::Delivered,
                    SendDirectTextOutcome::Delivered { local_record_id },
                ),
                Err(failure) => (
                    LxmfDelivery::Failed(failure),
                    SendDirectTextOutcome::Failed {
                        local_record_id,
                        failure,
                    },
                ),
            };
            history.lock().await.settle(local_record_id, delivery);
            if let Some(lifecycle) = lifecycle.upgrade() {
                lifecycle.attempts().remove(&local_record_id);
            }
            shared.notify();
            let _unobserved = completion.send(outcome);
        });
        attempts.insert(local_record_id, attempt);
        completed
    }

    /// Stop the worker and every send, fail records still `Sending`, and close pooled Links.
    ///
    /// Waits at most [`STOP_JOIN_TIMEOUT`]. The node itself keeps running.
    pub async fn stop(&self) -> Result<(), DirectServiceStopError> {
        self.shared.health.stop();
        let _changed = self.lifecycle.shutdown.send(true);
        let deadline = Instant::now() + STOP_JOIN_TIMEOUT;
        let _admission = tokio::time::timeout_at(deadline, self.lifecycle.admission.lock())
            .await
            .map_err(|_| DirectServiceStopError::JoinTimedOut)?;
        self.lifecycle.abort_all();
        let failed = tokio::time::timeout_at(deadline, self.history.lock())
            .await
            .map_err(|_| DirectServiceStopError::JoinTimedOut)?
            .fail_sending(DirectSendFailure::LocalNodeStopped);
        if failed > 0 {
            self.shared.notify();
        }
        let joined = self.lifecycle.join(deadline).await;
        for link in self.shared.links.take_all() {
            tokio::time::timeout_at(deadline, self.shared.network.close_link(link))
                .await
                .map_err(|_| DirectServiceStopError::JoinTimedOut)?;
        }
        joined
    }
}

#[cfg(test)]
pub(crate) mod tests;
