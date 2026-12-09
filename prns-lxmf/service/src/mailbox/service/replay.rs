//! The send queue: starts a send for each queued record while slots are free,
//! then sleeps until a message is queued or a send finishes.

use std::sync::{Arc, Weak};

use tokio::sync::watch;

use super::{Durable, Persistence, STORAGE_RETRY_MAX_WAIT};
use crate::direct::{deliver, Lifecycle};
use crate::health::LxmfHealthState;
use crate::mailbox::error::MailboxFailure;
use crate::mailbox::request::{AttemptCompletion, QueuedAttempt, Reply, Request};
use crate::record::DirectSendFailure;

pub(super) async fn run(
    durable: Arc<Durable>,
    lifecycle: Weak<Lifecycle>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let filled = fill(&durable, &lifecycle).await;
        let recovery = async {
            match filled {
                Ok(()) => std::future::pending::<()>().await,
                Err(_) => tokio::time::sleep(STORAGE_RETRY_MAX_WAIT).await,
            }
        };
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            () = durable.wake.notified() => {}
            () = recovery => {}
        }
    }
}

/// Page through the queue, oldest first, starting a send for every record that
/// has none until every send slot is taken.
async fn fill(durable: &Arc<Durable>, lifecycle: &Weak<Lifecycle>) -> Result<(), MailboxFailure> {
    let _queue = durable.queue.lock().await;
    let capacity = durable.shared.limits.max_active_sends;
    let mut after = None;
    loop {
        if durable.shared.health.state() == LxmfHealthState::Stopped {
            return Ok(());
        }
        let Some(owner) = lifecycle.upgrade() else {
            return Ok(());
        };
        if owner.attempts().len() >= capacity {
            return Ok(());
        }
        drop(owner);
        let request = Request::Replay {
            after,
            limit: durable.page_rows,
        };
        let Reply::Queued(page) = durable.submit(request).await? else {
            return Err(MailboxFailure::UnexpectedReply);
        };
        let last_page = u32::try_from(page.len()).is_ok_and(|rows| rows < durable.page_rows);
        for queued in page {
            let id = queued.key.local_record_id;
            after = Some(id);
            let Some(owner) = lifecycle.upgrade() else {
                return Ok(());
            };
            let mut attempts = owner.attempts();
            if attempts.len() >= capacity {
                return Ok(());
            }
            if attempts.contains_key(&id) {
                continue;
            }
            let send = tokio::spawn(send(Arc::clone(durable), lifecycle.clone(), queued));
            attempts.insert(id, send);
            durable.shared.notify();
        }
        if last_page {
            return Ok(());
        }
    }
}

/// Deliver one queued record and settle it. Settlement is retried until it
/// is stored or the service stops; until then the record stays queued. A
/// record whose send stopped with the node stays queued for the next start.
async fn send(durable: Arc<Durable>, lifecycle: Weak<Lifecycle>, queued: QueuedAttempt) {
    let delivered = deliver(&durable.shared, queued.destination, &queued.exact_wire).await;
    let completion = match delivered {
        Ok(_receipt) => Some(AttemptCompletion::Delivered),
        Err(DirectSendFailure::LocalNodeStopped) => {
            durable.shared.health.stop();
            None
        }
        Err(
            failure @ (DirectSendFailure::NoRoute
            | DirectSendFailure::LinkFailed
            | DirectSendFailure::DeliveryTimedOut
            | DirectSendFailure::Busy
            | DirectSendFailure::HostRefused),
        ) => Some(AttemptCompletion::Failed(failure)),
    };
    if let Some(completion) = completion {
        let request = Request::CompleteAttempt {
            key: queued.key,
            completion,
        };
        let _settled = durable
            .submit_persistently(request, Persistence::UntilStopped)
            .await;
        durable.shared.notify();
    }
    {
        let _queue = durable.queue.lock().await;
        if let Some(owner) = lifecycle.upgrade() {
            owner.attempts().remove(&queued.key.local_record_id);
        }
    }
    durable.shared.notify();
    durable.wake.notify_one();
}
