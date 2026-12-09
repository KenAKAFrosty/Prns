//! Parse failures and their counted categories.

use crate::limits::LimitKind;

/// A malformed, over-budget or unsupported LXMF message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// The fixed LXMF prefix or payload is incomplete.
    #[error("LXMF wire is {actual} bytes; at least {minimum} are required")]
    TooShort { minimum: usize, actual: usize },
    /// A MessagePack object ended before all declared bytes were available.
    #[error("MessagePack value at offset {offset} needs {needed} bytes; {available} remain")]
    Truncated {
        offset: usize,
        needed: usize,
        available: usize,
    },
    /// MessagePack length arithmetic overflowed the target architecture.
    #[error("MessagePack length at offset {offset} overflows usize")]
    LengthOverflow { offset: usize },
    /// The reserved MessagePack marker `0xc1` was encountered.
    #[error("reserved MessagePack marker at offset {offset}")]
    ReservedMarker { offset: usize },
    /// A MessagePack string did not contain valid UTF-8.
    #[error("invalid MessagePack UTF-8 string at offset {offset}")]
    InvalidUtf8 { offset: usize },
    /// MessagePack extension type `-1`, which Python decodes as a datetime.
    #[error("MessagePack timestamp extension at offset {offset} is unsupported")]
    UnsupportedTimestampExtension { offset: usize },
    /// A caller-chosen resource ceiling was exceeded.
    #[error("{kind:?} limit exceeded at offset {offset}: {actual} > {maximum}")]
    LimitExceeded {
        kind: LimitKind,
        actual: usize,
        maximum: usize,
        offset: usize,
    },
    /// More bytes followed the payload array.
    #[error("{trailing} trailing bytes after offset {offset}")]
    TrailingBytes { offset: usize, trailing: usize },
    /// The destination hash in the message is not the local destination that received it.
    #[error("LXMF destination does not match the receiving destination")]
    DestinationMismatch,
    /// The payload is not a MessagePack array.
    #[error("LXMF payload marker 0x{marker:02x} is not an array")]
    PayloadNotArray { marker: u8 },
    /// The payload array has fewer than the four required items.
    #[error("LXMF payload has {count} items; at least 4 are required")]
    TooFewPayloadItems { count: usize },
    /// The timestamp is not a MessagePack float64.
    #[error("LXMF timestamp marker 0x{marker:02x} is not float64")]
    InvalidTimestamp { marker: u8 },
    /// The title is neither MessagePack binary nor string.
    #[error("LXMF title marker 0x{marker:02x} is neither binary nor string")]
    InvalidTitle { marker: u8 },
    /// The content is neither MessagePack binary nor string.
    #[error("LXMF content marker 0x{marker:02x} is neither binary nor string")]
    InvalidContent { marker: u8 },
    /// The fields value is not a MessagePack map.
    #[error("LXMF fields marker 0x{marker:02x} is not a map")]
    InvalidFields { marker: u8 },
    /// A stamped payload's first four items do not survive Python re-encoding unchanged.
    #[error("stamped LXMF payload is not a fixed point under Python u-msgpack encoding")]
    NonCanonicalStampedPayload,
    /// A map key whose Python equality is not modelled (float, array, map or datetime).
    #[error("unsupported MessagePack map key at offset {offset}")]
    UnsupportedMapKey { offset: usize },
    /// A map contains keys that are equal under Python semantics.
    #[error("duplicate MessagePack map key at offset {offset}")]
    DuplicateMapKey { offset: usize },
}

/// The category of a [`WireError`], for counting rejected messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WireErrorKind {
    /// [`WireError::TooShort`], [`WireError::Truncated`] or [`WireError::LengthOverflow`].
    Truncated,
    /// [`WireError::ReservedMarker`] or [`WireError::InvalidUtf8`].
    MalformedMessagePack,
    /// [`WireError::UnsupportedTimestampExtension`].
    TimestampExtension,
    /// [`WireError::LimitExceeded`].
    LimitExceeded,
    /// [`WireError::TrailingBytes`].
    TrailingBytes,
    /// [`WireError::DestinationMismatch`].
    DestinationMismatch,
    /// [`WireError::PayloadNotArray`] or [`WireError::TooFewPayloadItems`].
    PayloadShape,
    /// [`WireError::InvalidTimestamp`].
    Timestamp,
    /// [`WireError::InvalidTitle`] or [`WireError::InvalidContent`].
    TitleOrContent,
    /// [`WireError::InvalidFields`].
    Fields,
    /// [`WireError::NonCanonicalStampedPayload`].
    NonCanonicalStampedPayload,
    /// [`WireError::UnsupportedMapKey`] or [`WireError::DuplicateMapKey`].
    MapKey,
}

impl WireError {
    /// The counted category of this failure.
    pub const fn kind(&self) -> WireErrorKind {
        match self {
            Self::TooShort { .. } | Self::Truncated { .. } | Self::LengthOverflow { .. } => {
                WireErrorKind::Truncated
            }
            Self::ReservedMarker { .. } | Self::InvalidUtf8 { .. } => {
                WireErrorKind::MalformedMessagePack
            }
            Self::UnsupportedTimestampExtension { .. } => WireErrorKind::TimestampExtension,
            Self::LimitExceeded { .. } => WireErrorKind::LimitExceeded,
            Self::TrailingBytes { .. } => WireErrorKind::TrailingBytes,
            Self::DestinationMismatch => WireErrorKind::DestinationMismatch,
            Self::PayloadNotArray { .. } | Self::TooFewPayloadItems { .. } => {
                WireErrorKind::PayloadShape
            }
            Self::InvalidTimestamp { .. } => WireErrorKind::Timestamp,
            Self::InvalidTitle { .. } | Self::InvalidContent { .. } => {
                WireErrorKind::TitleOrContent
            }
            Self::InvalidFields { .. } => WireErrorKind::Fields,
            Self::NonCanonicalStampedPayload => WireErrorKind::NonCanonicalStampedPayload,
            Self::UnsupportedMapKey { .. } | Self::DuplicateMapKey { .. } => WireErrorKind::MapKey,
        }
    }
}

/// Caller-provided output storage was too small.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("output needs {required} bytes; {available} are available")]
pub struct BufferError {
    /// Required byte count.
    pub required: usize,
    /// Available byte count.
    pub available: usize,
}
