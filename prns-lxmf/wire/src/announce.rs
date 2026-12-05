//! The app data of an `lxmf.delivery` announce, read the way Python LXMF reads it.
//!
//! Python LXMF accepts two forms. The original form is the display name as raw
//! UTF-8. The current form is a MessagePack array whose first item is the
//! display name, whose second is the stamp cost and whose third lists
//! supported functionality; Python reads only the items it needs and ignores
//! the rest. Reading never fails: anything Python would not understand reads
//! as "absent".

use core::str;

use crate::error::BufferError;
use crate::limits::WireLimits;
use crate::msgpack::{MessagePackKind, MessagePackValue, Scanner};

const FIXARRAY_FIRST: u8 = 0x90;
const FIXARRAY_LAST: u8 = 0x9f;
const ARRAY16_MARKER: u8 = 0xdc;
const NIL_MARKER: u8 = 0xc0;
const EMPTY_ARRAY_MARKER: u8 = 0x90;
const CURRENT_FORM_MARKER: u8 = 0x93;
const DISPLAY_NAME_INDEX: usize = 0;
const STAMP_COST_INDEX: usize = 1;
const SUPPORTED_FUNCTIONALITY_INDEX: usize = 2;
const SCAN_STEPS_PER_BYTE: usize = 16;
const MIN_SCAN_STEPS: usize = 32;
const MAX_ANNOUNCE_NESTING: usize = 8;

/// The display name in an announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnouncedDisplayName<'a> {
    /// No name, an empty announce, or a nil first item.
    Absent,
    /// The original form: the whole app data is the name, used verbatim.
    Raw(&'a str),
    /// The first item of the array form. Python removes NULs and trims it;
    /// see [`normalize_lxmf_display_name`].
    Structured(&'a str),
    /// A name Python would also discard: not UTF-8, not binary, or longer than
    /// the caller's bound.
    Unreadable,
}

/// The stamp cost in an announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnouncedStampCost {
    /// No second item, nil, zero or negative: senders attach no stamp.
    NotRequired,
    /// Python LXMF senders attach a proof-of-work stamp of at least this cost.
    Required(u64),
    /// The second item is not an integer. Python would fail to send; the cost is unknown.
    Unreadable,
}

/// The parts of an announce that Prns uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LxmfAnnounce<'a> {
    /// Display name.
    pub display_name: AnnouncedDisplayName<'a>,
    /// Stamp cost.
    pub stamp_cost: AnnouncedStampCost,
    /// The third item when it is an array.
    pub supported_functionality: Option<MessagePackValue<'a>>,
}

impl LxmfAnnounce<'_> {
    const ABSENT: Self = Self {
        display_name: AnnouncedDisplayName::Absent,
        stamp_cost: AnnouncedStampCost::NotRequired,
        supported_functionality: None,
    };
}

/// Why an announce could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AnnounceEncodeError {
    /// The display name is not UTF-8 or is too long for MessagePack.
    #[error("display name is not UTF-8 or exceeds MessagePack's length range")]
    InvalidDisplayName,
    /// The output cannot hold the announce.
    #[error(transparent)]
    OutputTooSmall(#[from] BufferError),
}

/// Read announce app data. `maximum_display_name_bytes` bounds the name the
/// caller is willing to keep; a longer name reads as unreadable.
pub fn parse_lxmf_announce(app_data: &[u8], maximum_display_name_bytes: usize) -> LxmfAnnounce<'_> {
    let Some(&marker) = app_data.first() else {
        return LxmfAnnounce::ABSENT;
    };
    if !matches!(marker, FIXARRAY_FIRST..=FIXARRAY_LAST | ARRAY16_MARKER) {
        let display_name = match str::from_utf8(app_data) {
            Ok(name) if name.len() <= maximum_display_name_bytes => AnnouncedDisplayName::Raw(name),
            Ok(_) | Err(_) => AnnouncedDisplayName::Unreadable,
        };
        return LxmfAnnounce {
            display_name,
            ..LxmfAnnounce::ABSENT
        };
    }
    let Some((count, mut cursor)) = array_header(app_data, marker) else {
        return LxmfAnnounce {
            display_name: AnnouncedDisplayName::Unreadable,
            stamp_cost: AnnouncedStampCost::Unreadable,
            supported_functionality: None,
        };
    };

    let limits = WireLimits {
        max_wire_bytes: app_data.len(),
        max_value_bytes: app_data.len(),
        max_container_items: app_data.len(),
        max_total_values: app_data.len(),
        max_scan_steps: app_data
            .len()
            .saturating_mul(SCAN_STEPS_PER_BYTE)
            .max(MIN_SCAN_STEPS),
        max_nesting_depth: MAX_ANNOUNCE_NESTING,
    };
    let mut scanner = Scanner::new(app_data, limits);
    let mut announce = LxmfAnnounce::ABSENT;
    for index in 0..count.min(SUPPORTED_FUNCTIONALITY_INDEX + 1) {
        let Ok(scanned) = scanner.scan_value(cursor, 2) else {
            return unreadable_from(announce, index);
        };
        let item = &app_data[cursor..scanned.end];
        cursor = scanned.end;
        match index {
            DISPLAY_NAME_INDEX => {
                announce.display_name = display_name(item, scanned.kind, maximum_display_name_bytes)
            }
            STAMP_COST_INDEX => announce.stamp_cost = stamp_cost(item, scanned.kind),
            _ => {
                announce.supported_functionality = match scanned.kind {
                    MessagePackKind::Array => Some(MessagePackValue::from_scanned(
                        item,
                        scanned.kind,
                        scanned.canonicality,
                    )),
                    MessagePackKind::Nil
                    | MessagePackKind::Boolean
                    | MessagePackKind::Integer
                    | MessagePackKind::Float32
                    | MessagePackKind::Float64
                    | MessagePackKind::String
                    | MessagePackKind::Binary
                    | MessagePackKind::Map
                    | MessagePackKind::Extension => None,
                }
            }
        }
    }
    announce
}

fn unreadable_from(mut announce: LxmfAnnounce<'_>, failed_index: usize) -> LxmfAnnounce<'_> {
    match failed_index {
        DISPLAY_NAME_INDEX => {
            announce.display_name = AnnouncedDisplayName::Unreadable;
            announce.stamp_cost = AnnouncedStampCost::Unreadable;
        }
        STAMP_COST_INDEX => announce.stamp_cost = AnnouncedStampCost::Unreadable,
        _ => {}
    }
    announce
}

fn display_name(item: &[u8], kind: MessagePackKind, maximum: usize) -> AnnouncedDisplayName<'_> {
    match kind {
        MessagePackKind::Nil => AnnouncedDisplayName::Absent,
        MessagePackKind::Binary => match binary_contents(item).map(str::from_utf8) {
            Some(Ok(name)) if name.len() <= maximum => AnnouncedDisplayName::Structured(name),
            Some(Ok(_) | Err(_)) | None => AnnouncedDisplayName::Unreadable,
        },
        MessagePackKind::Boolean
        | MessagePackKind::Integer
        | MessagePackKind::Float32
        | MessagePackKind::Float64
        | MessagePackKind::String
        | MessagePackKind::Array
        | MessagePackKind::Map
        | MessagePackKind::Extension => AnnouncedDisplayName::Unreadable,
    }
}

fn stamp_cost(item: &[u8], kind: MessagePackKind) -> AnnouncedStampCost {
    match kind {
        MessagePackKind::Nil => AnnouncedStampCost::NotRequired,
        MessagePackKind::Integer => match decode_integer(item) {
            Some(cost) if cost > 0 => u64::try_from(cost)
                .map_or(AnnouncedStampCost::Unreadable, AnnouncedStampCost::Required),
            Some(_) => AnnouncedStampCost::NotRequired,
            None => AnnouncedStampCost::Unreadable,
        },
        MessagePackKind::Boolean
        | MessagePackKind::Float32
        | MessagePackKind::Float64
        | MessagePackKind::String
        | MessagePackKind::Binary
        | MessagePackKind::Array
        | MessagePackKind::Map
        | MessagePackKind::Extension => AnnouncedStampCost::Unreadable,
    }
}

/// Apply Python LXMF's display-name projection to a structured name: remove
/// every NUL, then trim leading and trailing Unicode whitespace.
pub fn normalize_lxmf_display_name<'o>(
    display_name: &str,
    output: &'o mut [u8],
) -> Result<&'o str, BufferError> {
    let required = display_name
        .chars()
        .filter(|character| *character != '\0')
        .map(char::len_utf8)
        .sum::<usize>();
    let available = output.len();
    let Some(output) = output.get_mut(..required) else {
        return Err(BufferError {
            required,
            available,
        });
    };
    let mut cursor = 0;
    for character in display_name.chars().filter(|character| *character != '\0') {
        cursor += character.encode_utf8(&mut output[cursor..]).len();
    }
    // Every byte written came from whole `char`s of a `str`, so this cannot fail.
    Ok(str::from_utf8(output).map(str::trim).unwrap_or_default())
}

/// Encode `[display_name, nil, []]`: no stamp cost and no optional functionality.
pub fn encode_current_lxmf_announce(
    display_name: &[u8],
    output: &mut [u8],
) -> Result<usize, AnnounceEncodeError> {
    str::from_utf8(display_name).map_err(|_| AnnounceEncodeError::InvalidDisplayName)?;
    let header =
        binary_header_len(display_name.len()).ok_or(AnnounceEncodeError::InvalidDisplayName)?;
    let required = 1usize
        .checked_add(header)
        .and_then(|value| value.checked_add(display_name.len()))
        .and_then(|value| value.checked_add(2))
        .ok_or(AnnounceEncodeError::InvalidDisplayName)?;
    let available = output.len();
    let Some(output) = output.get_mut(..required) else {
        return Err(BufferError {
            required,
            available,
        }
        .into());
    };
    output[0] = CURRENT_FORM_MARKER;
    let mut cursor = 1;
    write_binary_header(display_name.len(), output, &mut cursor);
    output[cursor..cursor + display_name.len()].copy_from_slice(display_name);
    cursor += display_name.len();
    output[cursor] = NIL_MARKER;
    output[cursor + 1] = EMPTY_ARRAY_MARKER;
    Ok(cursor + 2)
}

fn array_header(raw: &[u8], marker: u8) -> Option<(usize, usize)> {
    match marker {
        FIXARRAY_FIRST..=FIXARRAY_LAST => Some((usize::from(marker & 0x0f), 1)),
        ARRAY16_MARKER => {
            let [_, first, second, ..] = raw else {
                return None;
            };
            Some((usize::from(u16::from_be_bytes([*first, *second])), 3))
        }
        _ => None,
    }
}

fn binary_contents(raw: &[u8]) -> Option<&[u8]> {
    let header = match raw.first().copied()? {
        0xc4 => 2,
        0xc5 => 3,
        0xc6 => 5,
        _ => return None,
    };
    raw.get(header..)
}

fn decode_integer(raw: &[u8]) -> Option<i128> {
    match raw {
        [value @ 0x00..=0x7f] => Some(i128::from(*value)),
        [value @ 0xe0..=0xff] => Some(i128::from(*value as i8)),
        [0xcc, value] => Some(i128::from(*value)),
        [0xcd, a, b] => Some(i128::from(u16::from_be_bytes([*a, *b]))),
        [0xce, a, b, c, d] => Some(i128::from(u32::from_be_bytes([*a, *b, *c, *d]))),
        [0xcf, a, b, c, d, e, f, g, h] => Some(i128::from(u64::from_be_bytes([
            *a, *b, *c, *d, *e, *f, *g, *h,
        ]))),
        [0xd0, value] => Some(i128::from(*value as i8)),
        [0xd1, a, b] => Some(i128::from(i16::from_be_bytes([*a, *b]))),
        [0xd2, a, b, c, d] => Some(i128::from(i32::from_be_bytes([*a, *b, *c, *d]))),
        [0xd3, a, b, c, d, e, f, g, h] => Some(i128::from(i64::from_be_bytes([
            *a, *b, *c, *d, *e, *f, *g, *h,
        ]))),
        _ => None,
    }
}

fn binary_header_len(length: usize) -> Option<usize> {
    if length <= u8::MAX as usize {
        Some(2)
    } else if length <= u16::MAX as usize {
        Some(3)
    } else if u32::try_from(length).is_ok() {
        Some(5)
    } else {
        None
    }
}

fn write_binary_header(length: usize, output: &mut [u8], cursor: &mut usize) {
    if length <= u8::MAX as usize {
        output[*cursor] = 0xc4;
        output[*cursor + 1] = length as u8;
        *cursor += 2;
    } else if length <= u16::MAX as usize {
        output[*cursor] = 0xc5;
        output[*cursor + 1..*cursor + 3].copy_from_slice(&(length as u16).to_be_bytes());
        *cursor += 3;
    } else {
        output[*cursor] = 0xc6;
        output[*cursor + 1..*cursor + 5].copy_from_slice(&(length as u32).to_be_bytes());
        *cursor += 5;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        encode_current_lxmf_announce, normalize_lxmf_display_name, parse_lxmf_announce,
        AnnouncedDisplayName, AnnouncedStampCost, LxmfAnnounce,
    };

    #[test]
    fn normalizes_display_name_like_python() {
        let mut output = [0u8; 32];
        let normalized = normalize_lxmf_display_name(" \0 Python \0 peer \t", &mut output)
            .expect("output is large enough");
        assert_eq!(normalized, "Python  peer");
    }

    #[test]
    fn encodes_the_current_form_and_reads_it_back() {
        let mut output = [0u8; 64];
        let len = encode_current_lxmf_announce(b"prns", &mut output).expect("encode");
        assert_eq!(&output[..len], b"\x93\xc4\x04prns\xc0\x90");
        let parsed = parse_lxmf_announce(&output[..len], 255);
        assert_eq!(
            parsed.display_name,
            AnnouncedDisplayName::Structured("prns")
        );
        assert_eq!(parsed.stamp_cost, AnnouncedStampCost::NotRequired);
        assert_eq!(
            parsed.supported_functionality.map(|value| value.raw()),
            Some(&b"\x90"[..])
        );
    }

    #[test]
    fn reads_every_form_python_reads() {
        let cases: [(&[u8], AnnouncedDisplayName<'_>, AnnouncedStampCost); 10] = [
            (
                b"",
                AnnouncedDisplayName::Absent,
                AnnouncedStampCost::NotRequired,
            ),
            (
                b"Personal Hopspot (Desktop)",
                AnnouncedDisplayName::Raw("Personal Hopspot (Desktop)"),
                AnnouncedStampCost::NotRequired,
            ),
            (
                b"\x90",
                AnnouncedDisplayName::Absent,
                AnnouncedStampCost::NotRequired,
            ),
            (
                b"\x91\xc4\x04peer",
                AnnouncedDisplayName::Structured("peer"),
                AnnouncedStampCost::NotRequired,
            ),
            (
                b"\x93\xc4\x04peer\x0c\x90",
                AnnouncedDisplayName::Structured("peer"),
                AnnouncedStampCost::Required(12),
            ),
            (
                b"\x94\xc4\x04peer\xc0\x90\xc0",
                AnnouncedDisplayName::Structured("peer"),
                AnnouncedStampCost::NotRequired,
            ),
            (
                b"\x92\xc4\x04peer\xff",
                AnnouncedDisplayName::Structured("peer"),
                AnnouncedStampCost::NotRequired,
            ),
            (
                b"\x92\xa4peer\xc4\x00",
                AnnouncedDisplayName::Unreadable,
                AnnouncedStampCost::Unreadable,
            ),
            (
                b"\xdc",
                AnnouncedDisplayName::Unreadable,
                AnnouncedStampCost::Unreadable,
            ),
            (
                b"\x92\xc4\x02\xff\xfe\x05",
                AnnouncedDisplayName::Unreadable,
                AnnouncedStampCost::Required(5),
            ),
        ];
        for (app_data, display_name, stamp_cost) in cases {
            let parsed = parse_lxmf_announce(app_data, 255);
            assert_eq!(
                (parsed.display_name, parsed.stamp_cost),
                (display_name, stamp_cost),
                "app data {app_data:02x?}"
            );
        }
    }

    #[test]
    fn a_name_longer_than_the_bound_is_unreadable_but_keeps_the_stamp_cost() {
        assert_eq!(
            parse_lxmf_announce(b"\x92\xc4\x04peer\x07", 3),
            LxmfAnnounce {
                display_name: AnnouncedDisplayName::Unreadable,
                stamp_cost: AnnouncedStampCost::Required(7),
                supported_functionality: None,
            }
        );
    }

    #[test]
    fn a_truncated_item_leaves_earlier_items_readable() {
        assert_eq!(
            parse_lxmf_announce(b"\x92\xc4\x04peer\xcd\x01", 255),
            LxmfAnnounce {
                display_name: AnnouncedDisplayName::Structured("peer"),
                stamp_cost: AnnouncedStampCost::Unreadable,
                supported_functionality: None,
            }
        );
    }
}
