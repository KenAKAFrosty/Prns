//! Ticket-derived stamps.

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::layout::TICKET_LENGTH;
use crate::message::LxmfMessageId;

/// Whether `stamp` is `SHA-256(ticket || message_id)[..16]` for a ticket the receiver issued.
///
/// The ticket must come from the receiver's own store of issued tickets. A
/// ticket carried in the fields of the message being checked proves nothing.
pub fn ticket_stamp_matches(
    stamp: &[u8; TICKET_LENGTH],
    message_id: &LxmfMessageId,
    issued_ticket: &[u8; TICKET_LENGTH],
) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(issued_ticket);
    hasher.update(message_id.as_bytes());
    let digest = hasher.finalize();
    digest[..TICKET_LENGTH].ct_eq(stamp).unwrap_u8() == 1
}
