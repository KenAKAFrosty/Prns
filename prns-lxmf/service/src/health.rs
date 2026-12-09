//! Service health and counted inbound rejections.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use prns_lxmf_wire::WireErrorKind;
use tokio::sync::watch;

/// Whether the service is keeping up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxmfHealthState {
    /// Every handed-off packet and announce was queued.
    Ready,
    /// A callback lane was full and dropped work; clears once the lane drains.
    Degraded,
    /// The service stopped.
    Stopped,
}

/// Why a received message was not retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InboundRejection {
    /// The bytes are not a message this crate accepts.
    Malformed(WireErrorKind),
    /// The signature does not verify against the sender's announced key.
    InvalidSignature,
    /// The packet is larger than one Link packet or one opportunistic packet.
    Oversized,
    /// The inbound callback lane was full.
    LaneFull,
    /// The inbound history quota is used up.
    InboundHistoryFull,
    /// The quota for messages from unknown senders is used up.
    UnverifiedHistoryFull,
    /// The retained-byte budget is used up.
    RetainedBytesFull,
    /// The mailbox could not store the message after retrying, or the service
    /// stopped before it could.
    MailboxUnavailable,
    /// Too many received messages were already waiting for the mailbox.
    MailboxBacklogFull,
}

/// Health snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxmfHealth {
    /// Current state.
    pub state: LxmfHealthState,
    /// Rejected inbound messages by reason, since the service started.
    pub rejections: BTreeMap<InboundRejection, u64>,
    /// Announces dropped because the announce lane was full, since the service started.
    pub dropped_announces: u64,
}

pub(crate) struct LaneHealth {
    current: Mutex<LxmfHealth>,
    refresh: watch::Sender<u64>,
}

impl LaneHealth {
    pub(crate) fn new(refresh: watch::Sender<u64>) -> Self {
        Self {
            current: Mutex::new(LxmfHealth {
                state: LxmfHealthState::Ready,
                rejections: BTreeMap::new(),
                dropped_announces: 0,
            }),
            refresh,
        }
    }

    fn current(&self) -> MutexGuard<'_, LxmfHealth> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn state(&self) -> LxmfHealthState {
        self.current().state
    }

    pub(crate) fn snapshot(&self) -> LxmfHealth {
        self.current().clone()
    }

    pub(crate) fn reject(&self, reason: InboundRejection) {
        {
            let mut current = self.current();
            let count = current.rejections.entry(reason).or_insert(0);
            *count = count.saturating_add(1);
        }
        self.notify();
    }

    pub(crate) fn drop_announce(&self) {
        {
            let mut current = self.current();
            current.dropped_announces = current.dropped_announces.saturating_add(1);
        }
        self.degrade();
        self.notify();
    }

    pub(crate) fn degrade(&self) {
        self.transition(LxmfHealthState::Ready, LxmfHealthState::Degraded);
    }

    pub(crate) fn recover(&self) {
        self.transition(LxmfHealthState::Degraded, LxmfHealthState::Ready);
    }

    pub(crate) fn stop(&self) {
        let previous = std::mem::replace(&mut self.current().state, LxmfHealthState::Stopped);
        if previous != LxmfHealthState::Stopped {
            self.notify();
        }
    }

    fn transition(&self, from: LxmfHealthState, to: LxmfHealthState) {
        let changed = {
            let mut current = self.current();
            let changed = current.state == from;
            if changed {
                current.state = to;
            }
            changed
        };
        if changed {
            self.notify();
        }
    }

    pub(crate) fn notify(&self) {
        self.refresh.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
        });
    }
}
