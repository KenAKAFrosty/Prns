//! A durable mailbox for direct LXMF messages, stored in the application's
//! own `redb` database.
//!
//! The crate never opens a database. The application creates the mailbox
//! tables with [`initialize_mailbox`] in its first-create transaction, and runs
//! each [`MailboxRequest`] with [`execute_mailbox_request`] on whatever owns
//! the database. [`DurableLxmfService`] sends those requests through a
//! [`MailboxSubmitter`].

mod error;
mod format;
mod limits;
mod request;
mod service;
mod store;

pub use error::{MailboxCorruption, MailboxFailure, MailboxQuota, StorageFailure};
pub use format::{MetaKey, MAILBOX_FORMAT, RECORD_METADATA_BYTES};
pub use limits::{MailboxLimit, MailboxLimits, MailboxLimitsError};
pub use request::{
    CancelOutcome, ConversationQuery, MailboxFuture, MailboxQuery, MailboxReply, MailboxRequest,
    MailboxSubmitter, RetryOutcome,
};
pub use service::{
    DurableLxmfService, DurableSendOutcome, DurableServiceStartError, PendingDurableLxmfService,
};
pub use store::{execute_mailbox_request, initialize_mailbox, validate_mailbox};
