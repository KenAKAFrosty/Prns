//! LXMF wire format without allocation: parse, authenticate, size and compose
//! LXMF messages, and read and write `lxmf.delivery` announce app data.
//!
//! Parsed views borrow their input. Every MessagePack walk is bounded by the
//! caller's [`WireLimits`]. Behaviour follows Python LXMF 1.1.0; the
//! deliberate differences are listed in `PROVENANCE.md`.

#![no_std]
#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::panic, clippy::unwrap_used))]

mod announce;
mod composer;
mod delivery;
mod destination;
mod error;
mod layout;
mod limits;
mod message;
mod msgpack;
mod signature;
mod stamp;

pub use announce::{
    encode_current_lxmf_announce, normalize_lxmf_display_name, parse_lxmf_announce,
    AnnounceEncodeError, AnnouncedDisplayName, AnnouncedStampCost, LxmfAnnounce,
};
pub use composer::{
    compose_basic_direct_lxmf, BasicLxmf, BasicLxmfComposeError, BasicLxmfSigner, OutgoingFields,
    PreparedBasicLxmf, MAX_LXMF_TIMESTAMP_UNIX_MS,
};
pub use delivery::{
    basic_lxmf_payload_fits_content_limit, encoded_basic_lxmf_payload_len,
    encoded_messagepack_binary_len, select_delivery, DeliveryDecision, DeliveryMethod,
    DesiredDelivery, Representation,
};
pub use destination::{
    lxmf_delivery_destination_hash, LXMF_APP_NAME, LXMF_DELIVERY_ASPECTS, LXMF_DELIVERY_NAME_HASH,
};
pub use error::{BufferError, WireError, WireErrorKind};
pub use layout::{
    ABSOLUTE_MAX_NESTING_DEPTH, DESTINATION_HASH_LENGTH, EMPTY_FIELDS_ENCODED_BYTES,
    ENCRYPTED_PACKET_MAX_CONTENT, IDENTITY_PUBLIC_KEY_LENGTH, LINK_PACKET_MAX_CONTENT,
    LXMF_OVERHEAD, MAX_LINK_PACKET_WIRE_BYTES, MESSAGE_ID_LENGTH, OPPORTUNISTIC_HEADER_LENGTH,
    POW_STAMP_LENGTH, RNS_ENCRYPTED_PACKET_MDU, RNS_LINK_MDU, SELECTION_OVERHEAD_BYTES,
    SIGNATURE_LENGTH, STRUCT_OVERHEAD, TICKET_LENGTH, TIMESTAMP_SIZE, WIRE_HEADER_LENGTH,
};
pub use limits::{LimitKind, WireLimits};
pub use message::{
    BytesEncoding, BytesView, CarrierIngress, CarrierKind, DestinationBinding, LxmfMessageId,
    MessageView, PayloadView, StampView,
};
pub use msgpack::{validate_messagepack_value, Canonicality, MessagePackKind, MessagePackValue};
pub use signature::{BoundSourceIdentity, SignatureError, SignatureVerifiedMessage};
pub use stamp::{
    ticket_stamp_matches, validate_pow_stamp, PowBudget, RequiredStampCost, StampAdmission,
    StampCostError, StampError, StampKind, StampPolicy, StampPolicyError, StampValidation,
    ValidatedMessage, POW_EXPAND_ROUNDS,
};
