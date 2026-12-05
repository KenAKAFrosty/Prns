//! What the durable service asks of the application's database owner.

use std::future::Future;
use std::pin::Pin;
use std::vec::Vec;

use personal_rns::wire::DestinationHash;

use super::error::MailboxFailure;
use super::limits::MailboxLimits;
use crate::direct::DeleteMessageOutcome;
use crate::record::{DirectSendFailure, InboundReceipt, LocalRecordId, LxmfDirection, LxmfMessage};

/// The future [`MailboxSubmitter::submit`] returns.
pub type MailboxFuture<'a> =
    Pin<Box<dyn Future<Output = Result<MailboxReply, MailboxFailure>> + Send + 'a>>;

/// The application's database owner.
///
/// An implementation hands the request to whatever already owns the
/// application's `redb::Database`, runs [`crate::execute_mailbox_request`]
/// there, and returns the reply. It returns [`MailboxFailure::Busy`] when that
/// owner's queue is full; the service retries. Once the owner has accepted a
/// request, it must run it even if the returned future is dropped.
pub trait MailboxSubmitter: Send + Sync + 'static {
    /// Run one request on the database owner.
    fn submit(&self, request: MailboxRequest) -> MailboxFuture<'_>;
}

/// One mailbox request. Only the service builds them.
#[derive(Debug)]
pub struct MailboxRequest(pub(crate) Request);

/// The reply to one [`MailboxRequest`].
#[derive(Debug)]
pub struct MailboxReply(pub(crate) Reply);

#[derive(Debug, Clone)]
pub(crate) enum Request {
    /// Start a new attempt generation for every queued record and return the
    /// limits.
    Start,
    InsertOutbound {
        exact_wire: Vec<u8>,
    },
    InsertInbound {
        exact_wire: Vec<u8>,
        receipt: InboundReceipt,
    },
    CompleteAttempt {
        key: AttemptKey,
        completion: AttemptCompletion,
    },
    Retry(LocalRecordId),
    Cancel(LocalRecordId),
    Delete(LocalRecordId),
    Prune {
        direction: LxmfDirection,
        keep: u64,
    },
    List(MailboxQuery),
    Conversations(ConversationQuery),
    Replay {
        after: Option<LocalRecordId>,
        limit: u32,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    Limits(MailboxLimits),
    Inserted(LxmfMessage),
    Inbound(InboundInsert),
    Completed,
    Retried(RetryOutcome),
    Cancelled(CancelOutcome),
    Deleted(DeleteMessageOutcome),
    Pruned(u64),
    Messages(Vec<LxmfMessage>),
    Queued(Vec<QueuedAttempt>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InboundInsert {
    Inserted,
    VerifiedReplacement,
    Duplicate,
}

/// One delivery run of a queued record. A retry or a service start begins a new
/// generation, so a late result from the previous run cannot settle the
/// record; the store ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttemptKey {
    pub(crate) local_record_id: LocalRecordId,
    pub(crate) generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttemptCompletion {
    Delivered,
    Failed(DirectSendFailure),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct QueuedAttempt {
    pub(crate) key: AttemptKey,
    pub(crate) destination: DestinationHash,
    pub(crate) exact_wire: Vec<u8>,
}

/// Result of [`crate::DurableLxmfService::retry_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryOutcome {
    /// The message is queued again and will be sent with the same wire bytes.
    Requeued,
    NotFound,
    /// Only a failed outbound message can be retried.
    NotFailed,
}

/// Result of [`crate::DurableLxmfService::cancel_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The message will not be sent. A send already on the wire may still arrive.
    Cancelled,
    NotFound,
    /// Only a queued or sending outbound message can be cancelled.
    NotQueued,
}

/// A page of messages, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxQuery {
    /// Only messages in this direction.
    pub direction: Option<LxmfDirection>,
    /// Only messages to or from this destination.
    pub peer: Option<DestinationHash>,
    /// Only records older than this one; the last ID of the previous page.
    pub before: Option<LocalRecordId>,
    /// Most messages to return. Capped at the mailbox's `max_page_rows`.
    pub limit: u32,
}

/// The newest message of each conversation, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationQuery {
    /// Only conversations whose newest record is older than this one.
    pub before: Option<LocalRecordId>,
    /// Most conversations to return. Capped at the mailbox's `max_page_rows`.
    pub limit: u32,
}
