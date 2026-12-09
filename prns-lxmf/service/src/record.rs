//! The retained form of one LXMF message.

use std::vec::Vec;

use personal_rns::interfaces::InterfaceId;
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::LxmfMessageId;

const MILLIS_PER_SECOND: f64 = 1_000.0;
const FIRST_UNREPRESENTABLE_MILLIS: f64 = 18_446_744_073_709_551_616.0;

/// Identifies one record. The in-memory history and the mailbox never reuse one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalRecordId(u64);

impl LocalRecordId {
    pub(crate) const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Numeric value, increasing in admission order.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Which side wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxmfDirection {
    /// Received from a peer.
    Inbound,
    /// Composed and sent by this service.
    Outbound,
}

/// Whether a received message's signature was checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxmfVerification {
    /// The signature verifies against the sender's announced key.
    Verified,
    /// No key is known for the sender yet. A later verified copy replaces this record's wire.
    SourceUnknown,
}

/// How a received message arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundCarrier {
    /// Link DATA on a Link to the local `lxmf.delivery` destination.
    Link,
    /// One encrypted packet to the local destination, without a Link.
    Opportunistic,
}

/// Facts recorded when a message is received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboundReceipt {
    /// Signature state.
    pub verification: LxmfVerification,
    /// Delivery method.
    pub carrier: InboundCarrier,
    /// Interface the packet arrived on.
    pub source_interface: InterfaceId,
}

/// Why a send attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DirectSendFailure {
    /// No path to the recipient was found.
    #[error("no path to the recipient")]
    NoRoute,
    /// The Link could not be established or stopped working.
    #[error("the Link to the recipient failed")]
    LinkFailed,
    /// The packet was sent but no proof arrived in time.
    #[error("no delivery proof arrived in time")]
    DeliveryTimedOut,
    /// The host's command lane or the Link was busy.
    #[error("the host is busy")]
    Busy,
    /// The host refused the command for a reason retrying cannot change.
    #[error("the host refused the command")]
    HostRefused,
    /// The host or this service stopped.
    #[error("the local node stopped")]
    LocalNodeStopped,
}

/// Whether a failed attempt is worth repeating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryDisposition {
    Transient,
    Final,
}

impl DirectSendFailure {
    pub(crate) const fn retry_disposition(self) -> RetryDisposition {
        match self {
            Self::NoRoute | Self::LinkFailed | Self::DeliveryTimedOut | Self::Busy => {
                RetryDisposition::Transient
            }
            Self::HostRefused | Self::LocalNodeStopped => RetryDisposition::Final,
        }
    }
}

/// Where a message stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxmfDelivery {
    /// Received from a peer.
    Received(InboundReceipt),
    /// Stored in the mailbox and waiting for a send slot.
    Queued,
    /// Waiting for a path, a Link or a delivery proof, possibly between retries.
    Sending,
    /// The recipient proved receipt of the Link packet.
    Delivered,
    /// Every attempt failed; the last failure is kept.
    Failed(DirectSendFailure),
    /// Cancelled in the mailbox before it was delivered.
    Cancelled,
}

/// The sender's timestamp in milliseconds, when it has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxmfTimestamp {
    /// Milliseconds since the Unix epoch, truncated from float64 seconds.
    UnixMillis(u64),
    /// Negative, not finite, or beyond `u64` milliseconds. The wire keeps the original value.
    Unrepresentable,
}

impl LxmfTimestamp {
    pub(crate) fn from_seconds(seconds: f64) -> Self {
        let millis = seconds * MILLIS_PER_SECOND;
        if millis.is_finite() && (0.0..FIRST_UNREPRESENTABLE_MILLIS).contains(&millis) {
            return Self::UnixMillis(millis as u64);
        }
        Self::Unrepresentable
    }
}

/// One retained LXMF message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxmfMessage {
    /// Local identifier.
    pub local_record_id: LocalRecordId,
    /// LXMF message ID.
    pub message_id: LxmfMessageId,
    /// Sender `lxmf.delivery` destination.
    pub source: DestinationHash,
    /// Recipient `lxmf.delivery` destination.
    pub destination: DestinationHash,
    /// Sender's timestamp.
    pub timestamp: LxmfTimestamp,
    /// Title bytes.
    pub title: Vec<u8>,
    /// Content bytes.
    pub content: Vec<u8>,
    /// The complete message, `destination || source || signature || payload`,
    /// as signed. Outbound retries resend exactly these bytes.
    pub exact_wire: Vec<u8>,
    /// Delivery state.
    pub delivery: LxmfDelivery,
}

impl LxmfMessage {
    /// Which side wrote the message.
    #[must_use]
    pub const fn direction(&self) -> LxmfDirection {
        match self.delivery {
            LxmfDelivery::Received(_) => LxmfDirection::Inbound,
            LxmfDelivery::Queued
            | LxmfDelivery::Sending
            | LxmfDelivery::Delivered
            | LxmfDelivery::Failed(_)
            | LxmfDelivery::Cancelled => LxmfDirection::Outbound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LxmfTimestamp;

    #[test]
    fn timestamps_outside_unsigned_milliseconds_are_unrepresentable() {
        assert_eq!(
            [
                1_700_000_000.123_f64,
                0.0,
                -0.001,
                f64::NAN,
                f64::INFINITY,
                1.0e17,
            ]
            .map(LxmfTimestamp::from_seconds),
            [
                LxmfTimestamp::UnixMillis(1_700_000_000_123),
                LxmfTimestamp::UnixMillis(0),
                LxmfTimestamp::Unrepresentable,
                LxmfTimestamp::Unrepresentable,
                LxmfTimestamp::Unrepresentable,
                LxmfTimestamp::Unrepresentable,
            ]
        );
    }
}
