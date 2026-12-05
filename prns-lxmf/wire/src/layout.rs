//! Fixed LXMF field sizes and the Python LXMF 1.1.0 delivery thresholds derived from them.

/// Length of an RNS destination hash.
pub const DESTINATION_HASH_LENGTH: usize = 16;
/// Length of an RNS identity public key (X25519 followed by Ed25519).
pub const IDENTITY_PUBLIC_KEY_LENGTH: usize = 64;
/// Length of an LXMF Ed25519 signature.
pub const SIGNATURE_LENGTH: usize = 64;
/// Bytes before the MessagePack payload: destination, source and signature.
pub const WIRE_HEADER_LENGTH: usize = DESTINATION_HASH_LENGTH * 2 + SIGNATURE_LENGTH;
/// Bytes before the payload of an opportunistic packet, which omits the destination hash.
pub const OPPORTUNISTIC_HEADER_LENGTH: usize = DESTINATION_HASH_LENGTH + SIGNATURE_LENGTH;
/// Length of an LXMF message ID.
pub const MESSAGE_ID_LENGTH: usize = 32;
/// Length of a proof-of-work stamp.
pub const POW_STAMP_LENGTH: usize = 32;
/// Length of a ticket and of a ticket-derived stamp.
pub const TICKET_LENGTH: usize = 16;

/// `LXMessage.TIMESTAMP_SIZE`.
pub const TIMESTAMP_SIZE: usize = 8;
/// `LXMessage.STRUCT_OVERHEAD`.
pub const STRUCT_OVERHEAD: usize = 8;
/// Bytes Python LXMF subtracts from the packed payload length before comparing
/// it with a delivery content limit: the timestamp plus the MessagePack
/// structure overhead.
pub const SELECTION_OVERHEAD_BYTES: usize = TIMESTAMP_SIZE + STRUCT_OVERHEAD;
/// `LXMessage.LXMF_OVERHEAD`.
pub const LXMF_OVERHEAD: usize = WIRE_HEADER_LENGTH + SELECTION_OVERHEAD_BYTES;

/// `RNS.Packet.ENCRYPTED_MDU` for the default 500-byte MTU.
pub const RNS_ENCRYPTED_PACKET_MDU: usize = 383;
/// `RNS.Link.MDU` for the default 500-byte MTU.
pub const RNS_LINK_MDU: usize = 431;

/// `LXMessage.ENCRYPTED_PACKET_MAX_CONTENT`: the largest content an
/// opportunistic single packet carries.
pub const ENCRYPTED_PACKET_MAX_CONTENT: usize =
    RNS_ENCRYPTED_PACKET_MDU + TIMESTAMP_SIZE - LXMF_OVERHEAD + DESTINATION_HASH_LENGTH;
/// `LXMessage.LINK_PACKET_MAX_CONTENT`: the largest content one Link packet carries.
pub const LINK_PACKET_MAX_CONTENT: usize = RNS_LINK_MDU - LXMF_OVERHEAD;
/// Largest complete LXMF message that fits one Link packet.
pub const MAX_LINK_PACKET_WIRE_BYTES: usize =
    WIRE_HEADER_LENGTH + LINK_PACKET_MAX_CONTENT + SELECTION_OVERHEAD_BYTES;

/// Encoded MessagePack length of an empty fields map.
pub const EMPTY_FIELDS_ENCODED_BYTES: usize = 1;
/// Recursion bound applied whatever the caller's configured nesting limit.
pub const ABSOLUTE_MAX_NESTING_DEPTH: usize = 32;

const _: () = assert!(ENCRYPTED_PACKET_MAX_CONTENT == 295);
const _: () = assert!(LINK_PACKET_MAX_CONTENT == 319);
const _: () = assert!(MAX_LINK_PACKET_WIRE_BYTES == RNS_LINK_MDU);
