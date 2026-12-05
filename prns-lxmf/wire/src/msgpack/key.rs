//! Python equality for the MessagePack values u-msgpack accepts as dictionary keys.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyClass<'a> {
    Nil,
    Boolean(bool),
    Integer(i128),
    String(&'a [u8]),
    Binary(&'a [u8]),
    Extension(i8, &'a [u8]),
}

impl KeyClass<'_> {
    /// Python treats `True == 1` and `False == 0`; every other cross-type pair is unequal.
    pub(super) fn python_eq(self, other: Self) -> bool {
        self.python_equality_class() == other.python_equality_class()
    }

    fn python_equality_class(self) -> Self {
        match self {
            Self::Boolean(value) => Self::Integer(i128::from(value)),
            Self::Nil
            | Self::Integer(_)
            | Self::String(_)
            | Self::Binary(_)
            | Self::Extension(_, _) => self,
        }
    }
}

/// Classify a scanned key, or `None` for keys whose Python equality is not modelled:
/// floats, arrays (decoded as tuples), maps (unhashable) and timestamp extensions.
pub(super) fn key_class(raw: &[u8]) -> Option<KeyClass<'_>> {
    let marker = *raw.first()?;
    match marker {
        0x00..=0x7f => Some(KeyClass::Integer(i128::from(marker))),
        0xe0..=0xff => Some(KeyClass::Integer(i128::from(marker as i8))),
        0xc0 => Some(KeyClass::Nil),
        0xc2 => Some(KeyClass::Boolean(false)),
        0xc3 => Some(KeyClass::Boolean(true)),
        0xcc => Some(KeyClass::Integer(i128::from(*raw.get(1)?))),
        0xcd => Some(KeyClass::Integer(i128::from(u16::from_be_bytes(
            raw.get(1..3)?.try_into().ok()?,
        )))),
        0xce => Some(KeyClass::Integer(i128::from(u32::from_be_bytes(
            raw.get(1..5)?.try_into().ok()?,
        )))),
        0xcf => Some(KeyClass::Integer(i128::from(u64::from_be_bytes(
            raw.get(1..9)?.try_into().ok()?,
        )))),
        0xd0 => Some(KeyClass::Integer(i128::from(*raw.get(1)? as i8))),
        0xd1 => Some(KeyClass::Integer(i128::from(i16::from_be_bytes(
            raw.get(1..3)?.try_into().ok()?,
        )))),
        0xd2 => Some(KeyClass::Integer(i128::from(i32::from_be_bytes(
            raw.get(1..5)?.try_into().ok()?,
        )))),
        0xd3 => Some(KeyClass::Integer(i128::from(i64::from_be_bytes(
            raw.get(1..9)?.try_into().ok()?,
        )))),
        0xa0..=0xbf => Some(KeyClass::String(raw.get(1..)?)),
        0xd9 => Some(KeyClass::String(raw.get(2..)?)),
        0xda => Some(KeyClass::String(raw.get(3..)?)),
        0xdb => Some(KeyClass::String(raw.get(5..)?)),
        0xc4 => Some(KeyClass::Binary(raw.get(2..)?)),
        0xc5 => Some(KeyClass::Binary(raw.get(3..)?)),
        0xc6 => Some(KeyClass::Binary(raw.get(5..)?)),
        0xd4..=0xd8 => extension_key(raw, 1),
        0xc7 => extension_key(raw, 2),
        0xc8 => extension_key(raw, 3),
        0xc9 => extension_key(raw, 5),
        0x80..=0x9f | 0xc1 | 0xca | 0xcb | 0xdc..=0xdf => None,
    }
}

fn extension_key(raw: &[u8], type_offset: usize) -> Option<KeyClass<'_>> {
    let extension_type = *raw.get(type_offset)? as i8;
    if extension_type == -1 {
        return None;
    }
    Some(KeyClass::Extension(
        extension_type,
        raw.get(type_offset + 1..)?,
    ))
}
