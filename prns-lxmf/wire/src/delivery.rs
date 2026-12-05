//! Python LXMF 1.1.0's choice between a single packet, a Link packet and a Resource.

use crate::layout::{
    ENCRYPTED_PACKET_MAX_CONTENT, LINK_PACKET_MAX_CONTENT, SELECTION_OVERHEAD_BYTES,
};

const ARRAY_AND_FLOAT64_TIMESTAMP_BYTES: usize = 1 + 9;

/// Delivery method the sender asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesiredDelivery {
    /// A single packet to the destination, without a Link, when it fits.
    Opportunistic,
    /// Over a Link.
    Direct,
}

/// Delivery method after falling back from opportunistic to direct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMethod {
    /// A single packet to the destination.
    Opportunistic,
    /// Over a Link.
    Direct,
}

/// How the message travels within the method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Representation {
    /// One RNS packet.
    Packet,
    /// One RNS Resource.
    Resource,
}

/// Python LXMF's delivery decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryDecision {
    /// Effective method.
    pub method: DeliveryMethod,
    /// Packet or Resource.
    pub representation: Representation,
}

/// Select the delivery method and representation for a selection content size.
pub const fn select_delivery(
    desired: DesiredDelivery,
    selection_content_size: usize,
) -> DeliveryDecision {
    match desired {
        DesiredDelivery::Opportunistic
            if selection_content_size <= ENCRYPTED_PACKET_MAX_CONTENT =>
        {
            DeliveryDecision {
                method: DeliveryMethod::Opportunistic,
                representation: Representation::Packet,
            }
        }
        DesiredDelivery::Opportunistic | DesiredDelivery::Direct
            if selection_content_size <= LINK_PACKET_MAX_CONTENT =>
        {
            DeliveryDecision {
                method: DeliveryMethod::Direct,
                representation: Representation::Packet,
            }
        }
        DesiredDelivery::Opportunistic | DesiredDelivery::Direct => DeliveryDecision {
            method: DeliveryMethod::Direct,
            representation: Representation::Resource,
        },
    }
}

/// Encoded MessagePack size of one binary value, or `None` beyond MessagePack's 32-bit length.
#[must_use]
pub fn encoded_messagepack_binary_len(value_bytes: usize) -> Option<usize> {
    let header_bytes: usize = if value_bytes <= u8::MAX as usize {
        2
    } else if value_bytes <= u16::MAX as usize {
        3
    } else if value_bytes <= u32::MAX as usize {
        5
    } else {
        return None;
    };
    header_bytes.checked_add(value_bytes)
}

/// Encoded length of a four-item payload with binary title and content.
///
/// `fields_encoded_bytes` is the complete encoded fields map. `None` reports overflow.
#[must_use]
pub fn encoded_basic_lxmf_payload_len(
    title_bytes: usize,
    content_bytes: usize,
    fields_encoded_bytes: usize,
) -> Option<usize> {
    ARRAY_AND_FLOAT64_TIMESTAMP_BYTES
        .checked_add(encoded_messagepack_binary_len(title_bytes)?)?
        .checked_add(encoded_messagepack_binary_len(content_bytes)?)?
        .checked_add(fields_encoded_bytes)
}

/// Whether a four-item payload fits a delivery content limit.
///
/// Python compares `len(payload) - 16` with the limit using signed integers;
/// this form cannot underflow for a short payload.
#[must_use]
pub fn basic_lxmf_payload_fits_content_limit(
    title_bytes: usize,
    content_bytes: usize,
    fields_encoded_bytes: usize,
    maximum_content_bytes: usize,
) -> bool {
    let Some(payload_len) =
        encoded_basic_lxmf_payload_len(title_bytes, content_bytes, fields_encoded_bytes)
    else {
        return false;
    };
    let Some(maximum_payload_len) = SELECTION_OVERHEAD_BYTES.checked_add(maximum_content_bytes)
    else {
        return false;
    };
    payload_len <= maximum_payload_len
}
