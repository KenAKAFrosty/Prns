//! Direct delivery whose messages live in the application's mailbox.

mod replay;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;
use std::vec::Vec;

use personal_rns::wire::DestinationHash;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch, Mutex, Notify};
use tokio::time::Instant;

use super::error::{MailboxFailure, MailboxQuota};
use super::request::{
    CancelOutcome, ConversationQuery, InboundInsert, MailboxQuery, MailboxRequest,
    MailboxSubmitter, Reply, Request, RetryOutcome,
};
use crate::direct::{
    prepare_outbound, run_worker, DeleteMessageOutcome, DeliveryLimits, DirectLimitsError,
    DirectNetwork, DirectServiceStopError, DirectText, Lane, Lifecycle, LocalLxmfIdentity,
    LxmfCallbacks, LxmfPeer, NetworkAnnounceFailure, SendRefusal, Shared, VerifiedInbound,
    STOP_JOIN_TIMEOUT,
};
use crate::health::{InboundRejection, LxmfHealth, LxmfHealthState};
use crate::record::{LocalRecordId, LxmfDelivery, LxmfDirection, LxmfMessage};

const STORAGE_RETRY_FIRST_WAIT: Duration = Duration::from_millis(25);
const STORAGE_RETRY_MAX_WAIT: Duration = Duration::from_secs(2);
/// Tries to store one received message before counting it as
/// [`InboundRejection::MailboxUnavailable`]. The waits between tries double
/// from 25 ms, about 3.2 seconds in all.
const INBOUND_STORAGE_TRIES: u32 = 8;
/// Received messages waiting for the mailbox. The worker hands each one over
/// without waiting, so a slow mailbox does not hold up announces and Links;
/// past this many, a message is counted as
/// [`InboundRejection::MailboxBacklogFull`].
const INBOUND_STORAGE_BACKLOG: usize = 32;

/// Result of [`DurableLxmfService::send_direct_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurableSendOutcome {
    /// Stored. It is sent in the background, and its state appears in
    /// [`DurableLxmfService::messages`].
    Queued {
        /// The stored record.
        local_record_id: LocalRecordId,
    },
    /// Nothing was stored.
    Refused(SendRefusal),
    /// The mailbox did not store the message.
    Mailbox(MailboxFailure),
}

/// Why the durable service did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DurableServiceStartError {
    /// `start` was called outside a Tokio runtime.
    #[error("no Tokio runtime is running")]
    NoTokioRuntime,
    /// The mailbox could not be read.
    #[error(transparent)]
    Mailbox(#[from] MailboxFailure),
}

/// A durable service whose callbacks exist but whose tasks have not started.
pub struct PendingDurableLxmfService {
    limits: DeliveryLimits,
    identity: LocalLxmfIdentity,
    callbacks: LxmfCallbacks,
    lane: Lane,
}

impl PendingDurableLxmfService {
    /// Start a new attempt generation for every queued message and read the
    /// mailbox limits, then start the worker, inbound storage and the send
    /// queue. Messages left queued by an earlier service are sent again; a
    /// send that service left running can no longer settle them.
    pub async fn start(
        self,
        network: Arc<dyn DirectNetwork>,
        mailbox: Arc<dyn MailboxSubmitter>,
    ) -> Result<DurableLxmfService, DurableServiceStartError> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| DurableServiceStartError::NoTokioRuntime)?;
        let Reply::Limits(mailbox_limits) = mailbox.submit(MailboxRequest(Request::Start)).await?.0
        else {
            return Err(MailboxFailure::UnexpectedReply.into());
        };
        let Self {
            limits,
            identity,
            callbacks,
            lane,
        } = self;
        let (shared, jobs) = Shared::new(identity, network, limits, &callbacks, lane);
        let durable = Arc::new(Durable {
            shared: Arc::clone(&shared),
            mailbox,
            wake: Notify::new(),
            queue: Mutex::new(()),
            page_rows: mailbox_limits.max_page_rows,
        });
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let (backlog, waiting) = mpsc::channel(INBOUND_STORAGE_BACKLOG);
        let admit = {
            let durable = Arc::clone(&durable);
            move |verified: VerifiedInbound| {
                let rejection = match backlog.try_send(verified) {
                    Ok(()) => None,
                    Err(TrySendError::Full(_)) => Some(InboundRejection::MailboxBacklogFull),
                    Err(TrySendError::Closed(_)) => Some(InboundRejection::MailboxUnavailable),
                };
                if let Some(rejection) = rejection {
                    durable.shared.health.reject(rejection);
                }
                std::future::ready(())
            }
        };
        let worker = runtime.spawn(run_worker(shared, jobs, shutdown_receiver.clone(), admit));
        let storage = runtime.spawn(
            Backlog {
                durable: Arc::clone(&durable),
                waiting,
            }
            .store(),
        );
        let lifecycle = Arc::new(Lifecycle::new(shutdown, vec![worker, storage]));
        let queue = runtime.spawn(replay::run(
            Arc::clone(&durable),
            Arc::downgrade(&lifecycle),
            shutdown_receiver,
        ));
        lifecycle.tasks().push(queue);
        Ok(DurableLxmfService {
            durable,
            lifecycle,
            callbacks,
        })
    }
}

pub(crate) struct Durable {
    shared: Arc<Shared>,
    mailbox: Arc<dyn MailboxSubmitter>,
    /// Wakes the send queue after a message is queued or a send slot frees up.
    wake: Notify,
    /// Held while the send queue reads a page and starts its sends, while a
    /// cancel settles and aborts a send, and while a finished send gives up
    /// its slot. A page therefore cannot start a send for a message that was
    /// cancelled or settled after the page was read.
    queue: Mutex<()>,
    page_rows: u32,
}

#[derive(Clone, Copy)]
enum Persistence {
    Tries(u32),
    UntilStopped,
}

impl Durable {
    async fn submit(&self, request: Request) -> Result<Reply, MailboxFailure> {
        Ok(self.mailbox.submit(MailboxRequest(request)).await?.0)
    }

    /// Repeat a request while the mailbox is busy or the database fails,
    /// waiting longer each time.
    async fn submit_persistently(
        &self,
        request: Request,
        persistence: Persistence,
    ) -> Result<Reply, MailboxFailure> {
        let mut wait = STORAGE_RETRY_FIRST_WAIT;
        let mut tried = 1_u32;
        loop {
            let failure = match self.submit(request.clone()).await {
                Ok(reply) => return Ok(reply),
                Err(failure) => failure,
            };
            let transient = match failure {
                MailboxFailure::Busy | MailboxFailure::Storage(_) => true,
                MailboxFailure::Capacity(_)
                | MailboxFailure::Corrupt(_)
                | MailboxFailure::AlreadyInitialized
                | MailboxFailure::InvalidLimits(_)
                | MailboxFailure::UnexpectedReply => false,
            };
            let exhausted = match persistence {
                Persistence::Tries(tries) => tried >= tries,
                Persistence::UntilStopped => false,
            };
            if !transient || exhausted {
                return Err(failure);
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(STORAGE_RETRY_MAX_WAIT);
            tried = tried.saturating_add(1);
        }
    }

    /// The engine has already proven receipt, so a busy mailbox is retried
    /// before the message is given up and counted.
    async fn store_inbound(&self, verified: VerifiedInbound) {
        let request = Request::InsertInbound {
            exact_wire: verified.content.exact_wire,
            receipt: verified.receipt,
        };
        let stored = self
            .submit_persistently(request, Persistence::Tries(INBOUND_STORAGE_TRIES))
            .await;
        let inserted = match stored {
            Ok(Reply::Inbound(inserted)) => Ok(inserted),
            Ok(_) => Err(MailboxFailure::UnexpectedReply),
            Err(failure) => Err(failure),
        };
        let rejection = match inserted {
            Ok(InboundInsert::Inserted | InboundInsert::VerifiedReplacement) => {
                self.shared.notify();
                return;
            }
            Ok(InboundInsert::Duplicate) => return,
            Err(MailboxFailure::Capacity(MailboxQuota::InboundRecords)) => {
                InboundRejection::InboundHistoryFull
            }
            Err(MailboxFailure::Capacity(MailboxQuota::UnverifiedInboundRecords)) => {
                InboundRejection::UnverifiedHistoryFull
            }
            Err(
                MailboxFailure::Capacity(MailboxQuota::OutboundRecords)
                | MailboxFailure::Busy
                | MailboxFailure::Storage(_)
                | MailboxFailure::Corrupt(_)
                | MailboxFailure::AlreadyInitialized
                | MailboxFailure::InvalidLimits(_)
                | MailboxFailure::UnexpectedReply,
            ) => InboundRejection::MailboxUnavailable,
        };
        self.shared.health.reject(rejection);
    }
}

/// Received messages waiting for the mailbox. Those still waiting when the
/// service stops are counted as [`InboundRejection::MailboxUnavailable`].
struct Backlog {
    durable: Arc<Durable>,
    waiting: mpsc::Receiver<VerifiedInbound>,
}

impl Backlog {
    /// Store received messages one at a time, in the order they arrived, until
    /// the worker stops handing them over.
    async fn store(mut self) {
        while let Some(verified) = self.waiting.recv().await {
            self.durable.store_inbound(verified).await;
        }
    }
}

impl Drop for Backlog {
    fn drop(&mut self) {
        self.waiting.close();
        while self.waiting.try_recv().is_ok() {
            self.durable
                .shared
                .health
                .reject(InboundRejection::MailboxUnavailable);
        }
    }
}

/// Sends and receives direct LXMF messages for one local identity, keeping
/// them in the application's mailbox.
#[derive(Clone)]
pub struct DurableLxmfService {
    durable: Arc<Durable>,
    lifecycle: Arc<Lifecycle>,
    callbacks: LxmfCallbacks,
}

impl DurableLxmfService {
    /// Create the callbacks before the node exists.
    pub fn prepare(
        identity: LocalLxmfIdentity,
        limits: DeliveryLimits,
    ) -> Result<(PendingDurableLxmfService, LxmfCallbacks), DirectLimitsError> {
        limits.validate()?;
        let (lane, callbacks) = Lane::new(identity.destination());
        let pending = PendingDurableLxmfService {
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
        self.durable.shared.local_destination
    }

    /// A receiver that changes whenever peers, health or stored messages may differ.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.durable.shared.refresh.subscribe()
    }

    /// Peers announced since the last [`Self::clear_discovered_peers`].
    pub async fn peers(&self) -> Vec<LxmfPeer> {
        self.durable.shared.peers.lock().await.discovered()
    }

    /// Health and rejection counts.
    #[must_use]
    pub fn health(&self) -> LxmfHealth {
        self.durable.shared.health.snapshot()
    }

    /// Hide current peers. They stay usable as recipients.
    pub async fn clear_discovered_peers(&self) {
        self.durable.shared.peers.lock().await.clear_discovered();
        self.durable.shared.notify();
    }

    /// Announce the local destination.
    pub async fn announce(&self) -> Result<(), NetworkAnnounceFailure> {
        let shared = &self.durable.shared;
        shared.network.announce(shared.local_destination).await
    }

    /// Compose a message and store it as queued. Returns once it is stored;
    /// delivery happens in the background, also after a restart.
    pub async fn send_direct_text(&self, text: DirectText<'_>) -> DurableSendOutcome {
        let shutdown = self.lifecycle.shutdown.subscribe();
        let prepared = match prepare_outbound(&self.durable.shared, shutdown, text).await {
            Ok(prepared) => prepared,
            Err(refusal) => return DurableSendOutcome::Refused(refusal),
        };
        let _admission = self.lifecycle.admission.lock().await;
        if self.durable.shared.health.state() == LxmfHealthState::Stopped {
            return DurableSendOutcome::Refused(SendRefusal::LocalNodeStopped);
        }
        let request = Request::InsertOutbound {
            exact_wire: prepared.exact_wire,
        };
        match self.durable.submit(request).await {
            Ok(Reply::Inserted(message)) => {
                self.durable.shared.notify();
                self.durable.wake.notify_one();
                DurableSendOutcome::Queued {
                    local_record_id: message.local_record_id,
                }
            }
            Ok(_) => DurableSendOutcome::Mailbox(MailboxFailure::UnexpectedReply),
            Err(failure) => DurableSendOutcome::Mailbox(failure),
        }
    }

    /// Queue a failed message again. It is resent with the same wire bytes.
    pub async fn retry_message(
        &self,
        local_record_id: LocalRecordId,
    ) -> Result<RetryOutcome, MailboxFailure> {
        let Reply::Retried(outcome) = self.durable.submit(Request::Retry(local_record_id)).await?
        else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        if outcome == RetryOutcome::Requeued {
            self.durable.shared.notify();
            self.durable.wake.notify_one();
        }
        Ok(outcome)
    }

    /// Stop sending a queued message and mark it cancelled.
    pub async fn cancel_message(
        &self,
        local_record_id: LocalRecordId,
    ) -> Result<CancelOutcome, MailboxFailure> {
        let queue = self.durable.queue.lock().await;
        let Reply::Cancelled(outcome) = self
            .durable
            .submit(Request::Cancel(local_record_id))
            .await?
        else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        if outcome == CancelOutcome::Cancelled {
            let attempt = self.lifecycle.attempts().remove(&local_record_id);
            if let Some(attempt) = attempt {
                attempt.abort();
            }
            drop(queue);
            self.durable.shared.notify();
            self.durable.wake.notify_one();
        }
        Ok(outcome)
    }

    /// Delete one stored message that is not queued.
    pub async fn delete_message(
        &self,
        local_record_id: LocalRecordId,
    ) -> Result<DeleteMessageOutcome, MailboxFailure> {
        let Reply::Deleted(outcome) = self
            .durable
            .submit(Request::Delete(local_record_id))
            .await?
        else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        if outcome == DeleteMessageOutcome::Deleted {
            self.durable.shared.notify();
        }
        Ok(outcome)
    }

    /// Delete the oldest messages of one direction, except queued ones, until
    /// at most `keep` remain. Returns how many were deleted.
    pub async fn prune_messages(
        &self,
        direction: LxmfDirection,
        keep: u64,
    ) -> Result<u64, MailboxFailure> {
        let Reply::Pruned(pruned) = self
            .durable
            .submit(Request::Prune { direction, keep })
            .await?
        else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        if pruned > 0 {
            self.durable.shared.notify();
        }
        Ok(pruned)
    }

    /// Stored messages, newest first. A queued message with a send in
    /// progress is reported as [`LxmfDelivery::Sending`].
    pub async fn messages(&self, query: MailboxQuery) -> Result<Vec<LxmfMessage>, MailboxFailure> {
        let Reply::Messages(messages) = self.durable.submit(Request::List(query)).await? else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        Ok(self.project_sending(messages))
    }

    /// The newest message of each conversation, newest first.
    pub async fn conversations(
        &self,
        query: ConversationQuery,
    ) -> Result<Vec<LxmfMessage>, MailboxFailure> {
        let Reply::Messages(messages) = self.durable.submit(Request::Conversations(query)).await?
        else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        Ok(self.project_sending(messages))
    }

    fn project_sending(&self, mut messages: Vec<LxmfMessage>) -> Vec<LxmfMessage> {
        let attempts = self.lifecycle.attempts();
        for message in &mut messages {
            if message.delivery == LxmfDelivery::Queued
                && attempts.contains_key(&message.local_record_id)
            {
                message.delivery = LxmfDelivery::Sending;
            }
        }
        messages
    }

    /// Stop the worker, the send queue and every send, and close pooled Links.
    /// Queued messages stay queued for the next generation.
    ///
    /// Waits at most [`STOP_JOIN_TIMEOUT`]. The node itself keeps running.
    pub async fn stop(&self) -> Result<(), DirectServiceStopError> {
        let shared = &self.durable.shared;
        shared.health.stop();
        let _changed = self.lifecycle.shutdown.send(true);
        let deadline = Instant::now() + STOP_JOIN_TIMEOUT;
        let _admission = tokio::time::timeout_at(deadline, self.lifecycle.admission.lock())
            .await
            .map_err(|_| DirectServiceStopError::JoinTimedOut)?;
        self.lifecycle.abort_all();
        let joined = self.lifecycle.join(deadline).await;
        for link in shared.links.take_all() {
            tokio::time::timeout_at(deadline, shared.network.close_link(link))
                .await
                .map_err(|_| DirectServiceStopError::JoinTimedOut)?;
        }
        shared.notify();
        joined
    }
}
