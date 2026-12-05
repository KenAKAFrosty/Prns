//! Borrowed views of complete LXMF messages and the carriers that deliver them.

mod payload;

use core::fmt;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::{BufferError, WireError};
use crate::layout::{
    DESTINATION_HASH_LENGTH, MESSAGE_ID_LENGTH, OPPORTUNISTIC_HEADER_LENGTH,
    SELECTION_OVERHEAD_BYTES, SIGNATURE_LENGTH, WIRE_HEADER_LENGTH,
};
use crate::limits::{LimitKind, WireLimits};

pub use payload::{BytesEncoding, BytesView, PayloadView, StampView};

/// `SHA-256(destination || source || payload_without_stamp)`, the LXMF message ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LxmfMessageId([u8; MESSAGE_ID_LENGTH]);

impl LxmfMessageId {
    /// Wrap message ID bytes.
    pub const fn new(bytes: [u8; MESSAGE_ID_LENGTH]) -> Self {
        Self(bytes)
    }

    /// Message ID bytes.
    pub const fn as_bytes(&self) -> &[u8; MESSAGE_ID_LENGTH] {
        &self.0
    }
}

/// The carrier an LXMF message arrived on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CarrierIngress<'a> {
    /// A single packet to the destination, which omits the destination hash.
    Opportunistic {
        /// Local destination that received the packet.
        implied_destination: &'a [u8; DESTINATION_HASH_LENGTH],
        /// Packet plaintext starting at the source hash.
        payload: &'a [u8],
    },
    /// Link DATA with RNS context `NONE`, carrying the complete message.
    LinkDataContextNone {
        /// Local destination the Link was established to.
        expected_destination: &'a [u8; DESTINATION_HASH_LENGTH],
        /// Complete LXMF bytes.
        payload: &'a [u8],
    },
    /// A completed RNS Resource carrying the complete message.
    ResourceComplete {
        /// Local destination the Resource's Link was established to.
        expected_destination: &'a [u8; DESTINATION_HASH_LENGTH],
        /// Complete LXMF bytes.
        payload: &'a [u8],
    },
}

impl fmt::Debug for CarrierIngress<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, payload) = match self {
            Self::Opportunistic { payload, .. } => ("Opportunistic", payload),
            Self::LinkDataContextNone { payload, .. } => ("LinkDataContextNone", payload),
            Self::ResourceComplete { payload, .. } => ("ResourceComplete", payload),
        };
        formatter
            .debug_struct(name)
            .field("payload_len", &payload.len())
            .finish()
    }
}

/// The carrier recorded on a parsed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarrierKind {
    /// Complete bytes parsed without a carrier.
    Complete,
    /// A single packet with an implied destination hash.
    Opportunistic,
    /// Link DATA with RNS context `NONE`.
    LinkDataContextNone,
    /// A completed RNS Resource.
    ResourceComplete,
}

/// Whether the message's destination hash was checked against a receiving destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationBinding {
    /// Parsed with [`MessageView::parse_complete`]; nothing vouches for the destination.
    Unchecked,
    /// The carrier delivered the message to this destination.
    Receiving,
}

/// A structurally valid LXMF message borrowed from its input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MessageView<'a> {
    destination_hash: &'a [u8; DESTINATION_HASH_LENGTH],
    source_hash: &'a [u8; DESTINATION_HASH_LENGTH],
    signature: &'a [u8; SIGNATURE_LENGTH],
    body: &'a [u8],
    payload: PayloadView<'a>,
    normalized_wire_len: usize,
    carrier: CarrierKind,
    binding: DestinationBinding,
}

impl<'a> MessageView<'a> {
    /// Parse complete LXMF bytes: destination, source, signature and payload.
    pub fn parse_complete(wire: &'a [u8], limits: WireLimits) -> Result<Self, WireError> {
        let destination_hash = split_destination(wire, limits)?;
        Self::parse_parts(
            destination_hash,
            &wire[DESTINATION_HASH_LENGTH..],
            wire.len(),
            CarrierKind::Complete,
            DestinationBinding::Unchecked,
            limits,
        )
    }

    /// Parse a message as delivered by one carrier.
    pub fn parse_ingress(
        ingress: CarrierIngress<'a>,
        limits: WireLimits,
    ) -> Result<Self, WireError> {
        match ingress {
            CarrierIngress::Opportunistic {
                implied_destination,
                payload,
            } => {
                let normalized_wire_len = payload
                    .len()
                    .checked_add(DESTINATION_HASH_LENGTH)
                    .ok_or(WireError::LengthOverflow { offset: 0 })?;
                if payload.len() <= OPPORTUNISTIC_HEADER_LENGTH {
                    return Err(WireError::TooShort {
                        minimum: OPPORTUNISTIC_HEADER_LENGTH + 1,
                        actual: payload.len(),
                    });
                }
                enforce_wire_limit(normalized_wire_len, limits)?;
                Self::parse_parts(
                    implied_destination,
                    payload,
                    normalized_wire_len,
                    CarrierKind::Opportunistic,
                    DestinationBinding::Receiving,
                    limits,
                )
            }
            CarrierIngress::LinkDataContextNone {
                expected_destination,
                payload,
            } => Self::parse_received_complete(
                payload,
                expected_destination,
                CarrierKind::LinkDataContextNone,
                limits,
            ),
            CarrierIngress::ResourceComplete {
                expected_destination,
                payload,
            } => Self::parse_received_complete(
                payload,
                expected_destination,
                CarrierKind::ResourceComplete,
                limits,
            ),
        }
    }

    fn parse_received_complete(
        wire: &'a [u8],
        expected_destination: &[u8; DESTINATION_HASH_LENGTH],
        carrier: CarrierKind,
        limits: WireLimits,
    ) -> Result<Self, WireError> {
        let destination_hash = split_destination(wire, limits)?;
        if destination_hash.ct_eq(expected_destination).unwrap_u8() != 1 {
            return Err(WireError::DestinationMismatch);
        }
        Self::parse_parts(
            destination_hash,
            &wire[DESTINATION_HASH_LENGTH..],
            wire.len(),
            carrier,
            DestinationBinding::Receiving,
            limits,
        )
    }

    fn parse_parts(
        destination_hash: &'a [u8; DESTINATION_HASH_LENGTH],
        body: &'a [u8],
        normalized_wire_len: usize,
        carrier: CarrierKind,
        binding: DestinationBinding,
        limits: WireLimits,
    ) -> Result<Self, WireError> {
        let too_short = WireError::TooShort {
            minimum: OPPORTUNISTIC_HEADER_LENGTH + 1,
            actual: body.len(),
        };
        let (source_hash, rest) = body
            .split_first_chunk::<DESTINATION_HASH_LENGTH>()
            .ok_or(too_short)?;
        let (signature, raw_payload) = rest
            .split_first_chunk::<SIGNATURE_LENGTH>()
            .ok_or(too_short)?;
        let payload = payload::parse_payload(raw_payload, limits)?;
        Ok(Self {
            destination_hash,
            source_hash,
            signature,
            body,
            payload,
            normalized_wire_len,
            carrier,
            binding,
        })
    }

    /// Destination hash, explicit in the message or implied by the carrier.
    pub const fn destination_hash(self) -> &'a [u8; DESTINATION_HASH_LENGTH] {
        self.destination_hash
    }

    /// Source `lxmf.delivery` destination hash.
    pub const fn source_hash(self) -> &'a [u8; DESTINATION_HASH_LENGTH] {
        self.source_hash
    }

    /// Ed25519 signature bytes.
    pub const fn signature(self) -> &'a [u8; SIGNATURE_LENGTH] {
        self.signature
    }

    /// Carrier bytes beginning at the source hash.
    pub const fn carrier_body(self) -> &'a [u8] {
        self.body
    }

    /// Parsed payload.
    pub const fn payload(self) -> PayloadView<'a> {
        self.payload
    }

    /// Complete length, counting a destination hash the carrier omitted.
    pub const fn normalized_wire_len(self) -> usize {
        self.normalized_wire_len
    }

    /// Carrier the message was parsed from.
    pub const fn carrier_kind(self) -> CarrierKind {
        self.carrier
    }

    /// Whether the carrier vouches for the destination hash.
    pub const fn destination_binding(self) -> DestinationBinding {
        self.binding
    }

    /// Python LXMF's content size for delivery selection: the packed payload
    /// length minus [`SELECTION_OVERHEAD_BYTES`], saturated at zero.
    pub fn selection_content_size(self) -> usize {
        self.payload
            .raw()
            .len()
            .saturating_sub(SELECTION_OVERHEAD_BYTES)
    }

    /// Calculate the message ID.
    pub fn message_id(self) -> LxmfMessageId {
        let mut hasher = Sha256::new();
        hasher.update(self.destination_hash);
        hasher.update(self.source_hash);
        for part in self.payload.unstamped_parts() {
            hasher.update(part);
        }
        LxmfMessageId(hasher.finalize().into())
    }

    /// Bytes required by [`Self::write_signature_input`].
    pub fn signature_input_len(self) -> usize {
        DESTINATION_HASH_LENGTH * 2 + self.payload.payload_without_stamp_len() + MESSAGE_ID_LENGTH
    }

    /// Write `destination || source || payload_without_stamp || message_id`.
    pub fn write_signature_input(self, output: &mut [u8]) -> Result<usize, BufferError> {
        let required = self.signature_input_len();
        let available = output.len();
        let Some(output) = output.get_mut(..required) else {
            return Err(BufferError {
                required,
                available,
            });
        };
        let message_id = self.message_id();
        let mut cursor = 0;
        let parts = [&self.destination_hash[..], &self.source_hash[..]]
            .into_iter()
            .chain(self.payload.unstamped_parts())
            .chain([&message_id.as_bytes()[..]]);
        for part in parts {
            let end = cursor + part.len();
            output[cursor..end].copy_from_slice(part);
            cursor = end;
        }
        Ok(cursor)
    }
}

impl fmt::Debug for MessageView<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageView")
            .field("normalized_wire_len", &self.normalized_wire_len)
            .field("carrier", &self.carrier)
            .field("binding", &self.binding)
            .field("carrier_body_len", &self.body.len())
            .field("payload", &self.payload)
            .finish()
    }
}

fn split_destination(
    wire: &[u8],
    limits: WireLimits,
) -> Result<&[u8; DESTINATION_HASH_LENGTH], WireError> {
    if wire.len() <= WIRE_HEADER_LENGTH {
        return Err(WireError::TooShort {
            minimum: WIRE_HEADER_LENGTH + 1,
            actual: wire.len(),
        });
    }
    enforce_wire_limit(wire.len(), limits)?;
    wire.first_chunk::<DESTINATION_HASH_LENGTH>()
        .ok_or(WireError::TooShort {
            minimum: WIRE_HEADER_LENGTH + 1,
            actual: wire.len(),
        })
}

fn enforce_wire_limit(actual: usize, limits: WireLimits) -> Result<(), WireError> {
    if actual > limits.max_wire_bytes {
        return Err(WireError::LimitExceeded {
            kind: LimitKind::WireBytes,
            actual,
            maximum: limits.max_wire_bytes,
            offset: 0,
        });
    }
    Ok(())
}
