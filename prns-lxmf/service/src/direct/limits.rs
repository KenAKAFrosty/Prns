//! Caller-chosen bounds on history, concurrent work, Links and retries.

use std::mem;
use std::time::Duration;

use prns_lxmf_wire::MAX_LINK_PACKET_WIRE_BYTES;

use crate::record::LxmfMessage;

/// Delivery attempts Python LXMF 1.1 makes before failing a direct message.
pub const PYTHON_DELIVERY_ATTEMPTS: u8 = 5;
/// Python LXMF 1.1's wait between direct delivery attempts.
pub const PYTHON_DELIVERY_RETRY_WAIT: Duration = Duration::from_secs(10);
/// How long Python LXMF 1.1 keeps an idle direct Link open.
pub const PYTHON_LINK_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

const RECORD_BUFFERS: usize = 3;

/// How one service sends: concurrency, Link reuse and retries. Every field is
/// required; the `PYTHON_*` constants give the reference client's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryLimits {
    /// Sends in flight at once.
    pub max_active_sends: usize,
    /// Open Links kept for reuse, one per recipient.
    pub max_open_links: usize,
    /// A Link unused for this long is closed.
    pub link_idle_timeout: Duration,
    /// Attempts per message before it fails, counting the first.
    pub delivery_attempts: u8,
    /// Wait between attempts after a transient failure.
    pub delivery_retry_wait: Duration,
}

/// What the in-memory history of a [`crate::DirectLxmfService`] retains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    /// Retained messages this service sent.
    pub max_outbound_messages: usize,
    /// Retained received messages, verified or not.
    pub max_inbound_messages: usize,
    /// Retained received messages whose sender's key is unknown. At most
    /// `max_inbound_messages`.
    pub max_unverified_inbound_messages: usize,
    /// Bytes of retained records: each record's struct plus its title, content and wire.
    pub max_retained_bytes: usize,
}

/// Bounds for one [`crate::DirectLxmfService`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectLimits {
    /// What the history retains.
    pub history: HistoryLimits,
    /// How messages are sent.
    pub delivery: DeliveryLimits,
}

/// A field that must not be zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectLimit {
    MaxOutboundMessages,
    MaxInboundMessages,
    MaxUnverifiedInboundMessages,
    MaxActiveSends,
    MaxOpenLinks,
    LinkIdleTimeout,
    DeliveryAttempts,
}

/// Why a limits value was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DirectLimitsError {
    /// A count or duration is zero.
    #[error("{0:?} must not be zero")]
    Zero(DirectLimit),
    /// More unverified messages than inbound messages.
    #[error("max_unverified_inbound_messages exceeds max_inbound_messages")]
    UnverifiedExceedsInbound,
    /// More sends in flight than outbound records.
    #[error("max_active_sends exceeds max_outbound_messages")]
    ActiveSendsExceedOutbound,
    /// More sends in flight than open Links, so concurrent sends to different
    /// recipients could find no Link to use.
    #[error("max_active_sends exceeds max_open_links")]
    ActiveSendsExceedOpenLinks,
    /// The byte budget cannot hold one record of the largest size.
    #[error("max_retained_bytes is {available}; one record needs up to {required}")]
    RetainedBytesTooSmall { required: usize, available: usize },
}

impl DeliveryLimits {
    /// Check that every bound is usable.
    pub fn validate(self) -> Result<(), DirectLimitsError> {
        let nonzero = [
            (self.max_active_sends, DirectLimit::MaxActiveSends),
            (self.max_open_links, DirectLimit::MaxOpenLinks),
            (
                usize::from(self.delivery_attempts),
                DirectLimit::DeliveryAttempts,
            ),
        ];
        if let Some((_, limit)) = nonzero.iter().find(|(value, _)| *value == 0) {
            return Err(DirectLimitsError::Zero(*limit));
        }
        if self.link_idle_timeout.is_zero() {
            return Err(DirectLimitsError::Zero(DirectLimit::LinkIdleTimeout));
        }
        if self.max_active_sends > self.max_open_links {
            return Err(DirectLimitsError::ActiveSendsExceedOpenLinks);
        }
        Ok(())
    }
}

impl DirectLimits {
    /// Check that every bound is usable.
    pub fn validate(self) -> Result<(), DirectLimitsError> {
        self.delivery.validate()?;
        let history = self.history;
        let nonzero = [
            (
                history.max_outbound_messages,
                DirectLimit::MaxOutboundMessages,
            ),
            (
                history.max_inbound_messages,
                DirectLimit::MaxInboundMessages,
            ),
            (
                history.max_unverified_inbound_messages,
                DirectLimit::MaxUnverifiedInboundMessages,
            ),
        ];
        if let Some((_, limit)) = nonzero.iter().find(|(value, _)| *value == 0) {
            return Err(DirectLimitsError::Zero(*limit));
        }
        if history.max_unverified_inbound_messages > history.max_inbound_messages {
            return Err(DirectLimitsError::UnverifiedExceedsInbound);
        }
        if self.delivery.max_active_sends > history.max_outbound_messages {
            return Err(DirectLimitsError::ActiveSendsExceedOutbound);
        }
        let required = largest_record_bytes();
        if history.max_retained_bytes < required {
            return Err(DirectLimitsError::RetainedBytesTooSmall {
                required,
                available: history.max_retained_bytes,
            });
        }
        Ok(())
    }
}

pub(crate) const fn largest_record_bytes() -> usize {
    mem::size_of::<LxmfMessage>() + RECORD_BUFFERS * MAX_LINK_PACKET_WIRE_BYTES
}

pub(crate) fn record_bytes(message: &LxmfMessage) -> usize {
    content_bytes(&message.title, &message.content, &message.exact_wire)
}

pub(crate) fn content_bytes(title: &[u8], content: &[u8], exact_wire: &[u8]) -> usize {
    mem::size_of::<LxmfMessage>()
        .saturating_add(title.len())
        .saturating_add(content.len())
        .saturating_add(exact_wire.len())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{DeliveryLimits, DirectLimit, DirectLimitsError};

    #[test]
    fn delivery_limits_that_could_strand_a_send_are_refused() {
        let usable = DeliveryLimits {
            max_active_sends: 2,
            max_open_links: 2,
            link_idle_timeout: Duration::from_secs(1),
            delivery_attempts: 1,
            delivery_retry_wait: Duration::ZERO,
        };
        assert_eq!(
            [
                usable,
                DeliveryLimits {
                    max_open_links: 1,
                    ..usable
                },
                DeliveryLimits {
                    max_active_sends: 0,
                    ..usable
                },
            ]
            .map(DeliveryLimits::validate),
            [
                Ok(()),
                Err(DirectLimitsError::ActiveSendsExceedOpenLinks),
                Err(DirectLimitsError::Zero(DirectLimit::MaxActiveSends)),
            ]
        );
    }
}
