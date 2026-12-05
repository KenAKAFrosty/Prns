//! The MessagePack payload `[timestamp, title, content, fields, stamp?, ...]`.

use core::fmt;

use crate::error::{BufferError, WireError};
use crate::layout::{POW_STAMP_LENGTH, TICKET_LENGTH};
use crate::limits::WireLimits;
use crate::msgpack::{Canonicality, MessagePackKind, MessagePackValue, Scanner};

const ARRAY_4_MARKER: u8 = 0x94;
const ARRAY_4_HEADER: &[u8] = &[ARRAY_4_MARKER];
const FLOAT64_MARKER: u8 = 0xcb;
const FLOAT64_ENCODED_LEN: usize = 9;
const REQUIRED_ITEMS: usize = 4;
const STAMP_INDEX: usize = 4;
const RETAINED_ITEMS: usize = STAMP_INDEX + 1;

/// How a title or content value was encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BytesEncoding {
    /// MessagePack binary, which Python LXMF sends.
    Binary,
    /// MessagePack UTF-8 string.
    String,
}

/// A title or content value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BytesView<'a> {
    bytes: &'a [u8],
    encoded_len: usize,
    encoding: BytesEncoding,
}

impl<'a> BytesView<'a> {
    /// Decoded bytes.
    pub const fn as_bytes(self) -> &'a [u8] {
        self.bytes
    }

    /// Encoded MessagePack length, including the marker and length prefix.
    pub const fn encoded_len(self) -> usize {
        self.encoded_len
    }

    /// Whether the sender used binary or string encoding.
    pub const fn encoding(self) -> BytesEncoding {
        self.encoding
    }
}

impl fmt::Debug for BytesView<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BytesView")
            .field("decoded_len", &self.bytes.len())
            .field("encoded_len", &self.encoded_len)
            .field("encoding", &self.encoding)
            .finish()
    }
}

/// The fifth payload item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampView<'a> {
    /// 16 bytes of binary: a ticket-derived stamp.
    Ticket(&'a [u8; TICKET_LENGTH]),
    /// 32 bytes of binary: a proof-of-work stamp.
    ProofOfWork(&'a [u8; POW_STAMP_LENGTH]),
    /// Any other value. Python LXMF ignores it unless the receiver requires a stamp.
    Unrecognized(MessagePackValue<'a>),
}

/// A structurally valid payload.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PayloadView<'a> {
    raw: &'a [u8],
    first_four: [&'a [u8]; REQUIRED_ITEMS],
    timestamp_bits: u64,
    title: BytesView<'a>,
    content: BytesView<'a>,
    fields: MessagePackValue<'a>,
    stamp: Option<StampView<'a>>,
}

impl<'a> PayloadView<'a> {
    /// Received payload bytes.
    pub const fn raw(self) -> &'a [u8] {
        self.raw
    }

    /// IEEE-754 bits of the float64 timestamp, in seconds since the Unix epoch.
    pub const fn timestamp_bits(self) -> u64 {
        self.timestamp_bits
    }

    /// Timestamp in seconds since the Unix epoch.
    pub fn timestamp(self) -> f64 {
        f64::from_bits(self.timestamp_bits)
    }

    /// Title.
    pub const fn title(self) -> BytesView<'a> {
        self.title
    }

    /// Content.
    pub const fn content(self) -> BytesView<'a> {
        self.content
    }

    /// Fields map.
    pub const fn fields(self) -> MessagePackValue<'a> {
        self.fields
    }

    /// Stamp, when the payload has a fifth item.
    pub const fn stamp(self) -> Option<StampView<'a>> {
        self.stamp
    }

    /// Length of the four-item payload covered by the message ID and signature.
    pub fn payload_without_stamp_len(self) -> usize {
        self.unstamped_parts().iter().map(|part| part.len()).sum()
    }

    /// Write the four-item payload exactly as Python LXMF hashes it.
    pub fn write_payload_without_stamp(self, output: &mut [u8]) -> Result<usize, BufferError> {
        let required = self.payload_without_stamp_len();
        let available = output.len();
        let Some(output) = output.get_mut(..required) else {
            return Err(BufferError {
                required,
                available,
            });
        };
        let mut cursor = 0;
        for part in self.unstamped_parts() {
            let end = cursor + part.len();
            output[cursor..end].copy_from_slice(part);
            cursor = end;
        }
        Ok(cursor)
    }

    /// The payload bytes Python LXMF hashes, in order.
    ///
    /// Without a stamp Python hashes the received bytes. With one, it repacks
    /// the first four items, which parsing has proven to be a fixed point.
    pub(crate) fn unstamped_parts(self) -> [&'a [u8]; 5] {
        match self.stamp {
            None => [self.raw, &[], &[], &[], &[]],
            Some(_) => [
                ARRAY_4_HEADER,
                self.first_four[0],
                self.first_four[1],
                self.first_four[2],
                self.first_four[3],
            ],
        }
    }
}

impl fmt::Debug for PayloadView<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PayloadView")
            .field("encoded_len", &self.raw.len())
            .field("title", &self.title)
            .field("content", &self.content)
            .field("fields", &self.fields)
            .field("stamp", &self.stamp)
            .finish()
    }
}

#[derive(Clone, Copy)]
struct Item<'a> {
    raw: &'a [u8],
    kind: MessagePackKind,
    canonicality: Canonicality,
}

pub(super) fn parse_payload(raw: &[u8], limits: WireLimits) -> Result<PayloadView<'_>, WireError> {
    let marker = *raw.first().ok_or(WireError::TooShort {
        minimum: 1,
        actual: 0,
    })?;
    let (count, header_len) = array_header(raw, marker)?;
    if count < REQUIRED_ITEMS {
        return Err(WireError::TooFewPayloadItems { count });
    }

    let mut scanner = Scanner::new(raw, limits);
    scanner.note_container(0, 1, count)?;
    let mut items = [Item {
        raw: &[],
        kind: MessagePackKind::Nil,
        canonicality: Canonicality::NonCanonical,
    }; RETAINED_ITEMS];
    let mut cursor = header_len;
    for index in 0..count {
        let scanned = scanner.scan_value(cursor, 2)?;
        if let Some(item) = items.get_mut(index) {
            *item = Item {
                raw: &raw[cursor..scanned.end],
                kind: scanned.kind,
                canonicality: scanned.canonicality,
            };
        }
        cursor = scanned.end;
    }
    if cursor != raw.len() {
        return Err(WireError::TrailingBytes {
            offset: cursor,
            trailing: raw.len() - cursor,
        });
    }

    let [timestamp_item, title_item, content_item, fields_item, stamp_item] = items;
    let timestamp_bits = match timestamp_item.raw {
        [FLOAT64_MARKER, bits @ ..] if timestamp_item.raw.len() == FLOAT64_ENCODED_LEN => {
            let mut encoded = [0_u8; 8];
            encoded.copy_from_slice(bits);
            u64::from_be_bytes(encoded)
        }
        _ => {
            return Err(WireError::InvalidTimestamp {
                marker: timestamp_item.raw[0],
            })
        }
    };
    let title = bytes_view(title_item).ok_or(WireError::InvalidTitle {
        marker: title_item.raw[0],
    })?;
    let content = bytes_view(content_item).ok_or(WireError::InvalidContent {
        marker: content_item.raw[0],
    })?;
    if fields_item.kind != MessagePackKind::Map {
        return Err(WireError::InvalidFields {
            marker: fields_item.raw[0],
        });
    }
    let first_four = [timestamp_item, title_item, content_item, fields_item];

    let stamp = if count > REQUIRED_ITEMS {
        if first_four
            .iter()
            .any(|item| item.canonicality != Canonicality::Canonical)
        {
            return Err(WireError::NonCanonicalStampedPayload);
        }
        Some(stamp_view(stamp_item))
    } else {
        None
    };

    Ok(PayloadView {
        raw,
        first_four: first_four.map(|item| item.raw),
        timestamp_bits,
        title,
        content,
        fields: MessagePackValue::from_scanned(
            fields_item.raw,
            fields_item.kind,
            fields_item.canonicality,
        ),
        stamp,
    })
}

fn array_header(raw: &[u8], marker: u8) -> Result<(usize, usize), WireError> {
    match marker {
        0x90..=0x9f => Ok((usize::from(marker & 0x0f), 1)),
        0xdc => {
            let length = raw.get(1..3).ok_or(WireError::Truncated {
                offset: 0,
                needed: 3,
                available: raw.len(),
            })?;
            Ok((usize::from(u16::from_be_bytes([length[0], length[1]])), 3))
        }
        0xdd => {
            let length = raw.get(1..5).ok_or(WireError::Truncated {
                offset: 0,
                needed: 5,
                available: raw.len(),
            })?;
            let count = u32::from_be_bytes([length[0], length[1], length[2], length[3]]);
            let count =
                usize::try_from(count).map_err(|_| WireError::LengthOverflow { offset: 0 })?;
            Ok((count, 5))
        }
        _ => Err(WireError::PayloadNotArray { marker }),
    }
}

fn bytes_view(item: Item<'_>) -> Option<BytesView<'_>> {
    let (prefix, encoding) = match item.raw.first()? {
        0xc4 => (2, BytesEncoding::Binary),
        0xc5 => (3, BytesEncoding::Binary),
        0xc6 => (5, BytesEncoding::Binary),
        0xa0..=0xbf => (1, BytesEncoding::String),
        0xd9 => (2, BytesEncoding::String),
        0xda => (3, BytesEncoding::String),
        0xdb => (5, BytesEncoding::String),
        _ => return None,
    };
    Some(BytesView {
        bytes: item.raw.get(prefix..)?,
        encoded_len: item.raw.len(),
        encoding,
    })
}

fn stamp_view(item: Item<'_>) -> StampView<'_> {
    let unrecognized = StampView::Unrecognized(MessagePackValue::from_scanned(
        item.raw,
        item.kind,
        item.canonicality,
    ));
    let Some(view) = bytes_view(item) else {
        return unrecognized;
    };
    match view.encoding {
        BytesEncoding::String => unrecognized,
        BytesEncoding::Binary => {
            if let Ok(ticket) = <&[u8; TICKET_LENGTH]>::try_from(view.bytes) {
                StampView::Ticket(ticket)
            } else if let Ok(proof) = <&[u8; POW_STAMP_LENGTH]>::try_from(view.bytes) {
                StampView::ProofOfWork(proof)
            } else {
                unrecognized
            }
        }
    }
}
