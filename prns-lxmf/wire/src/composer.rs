//! Composing an unstamped LXMF message that fits one Link packet.

use sha2::{Digest, Sha256};

use crate::delivery::encoded_basic_lxmf_payload_len;
use crate::error::BufferError;
use crate::layout::{
    DESTINATION_HASH_LENGTH, LINK_PACKET_MAX_CONTENT, MAX_LINK_PACKET_WIRE_BYTES,
    MESSAGE_ID_LENGTH, SELECTION_OVERHEAD_BYTES, SIGNATURE_LENGTH, WIRE_HEADER_LENGTH,
};
use crate::limits::WireLimits;
use crate::message::LxmfMessageId;
use crate::msgpack::{validate_messagepack_value, Canonicality, MessagePackKind};

const ARRAY_4_MARKER: u8 = 0x94;
const FLOAT64_MARKER: u8 = 0xcb;
const EMPTY_FIELDS: [u8; 1] = [0x80];
const MILLISECONDS_PER_SECOND: f64 = 1_000.0;
const FIELDS_MAX_NESTING: usize = 16;
const FIELDS_SCAN_STEPS_PER_BYTE: usize = 16;
const FIELDS_MIN_SCAN_STEPS: usize = 32;
const SIGNATURE_INPUT_CAPACITY: usize =
    DESTINATION_HASH_LENGTH * 2 + MAX_LINK_PACKET_WIRE_BYTES + MESSAGE_ID_LENGTH;

/// Largest whole-millisecond timestamp whose neighbours stay distinct after
/// conversion to float64 seconds.
pub const MAX_LXMF_TIMESTAMP_UNIX_MS: u64 = (1_u64 << 43) * 1_000 - 1;

/// Signs LXMF messages with the sender's Ed25519 identity key.
///
/// The composer does not know how the key is stored; tests can use any Ed25519 implementation.
pub trait BasicLxmfSigner {
    /// Sign the exact signature input and return the 64-byte signature.
    fn sign_lxmf(&self, input: &[u8]) -> [u8; SIGNATURE_LENGTH];
}

/// The fields map of an outgoing message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutgoingFields<'a> {
    /// The empty map, which Python LXMF sends by default.
    Empty,
    /// One canonical encoded MessagePack map.
    Encoded(&'a [u8]),
}

/// An unstamped message to compose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BasicLxmf<'a> {
    /// Recipient `lxmf.delivery` destination hash.
    pub destination: [u8; DESTINATION_HASH_LENGTH],
    /// Sender `lxmf.delivery` destination hash.
    pub source: [u8; DESTINATION_HASH_LENGTH],
    /// Send time in milliseconds since the Unix epoch.
    pub timestamp_unix_ms: u64,
    /// Title bytes, sent as MessagePack binary.
    pub title: &'a [u8],
    /// Content bytes, sent as MessagePack binary.
    pub content: &'a [u8],
    /// Fields map.
    pub fields: OutgoingFields<'a>,
}

/// A composed message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparedBasicLxmf {
    wire_len: usize,
    message_id: LxmfMessageId,
}

impl PreparedBasicLxmf {
    /// Bytes written to the output.
    pub const fn wire_len(self) -> usize {
        self.wire_len
    }

    /// Message ID.
    pub const fn message_id(self) -> LxmfMessageId {
        self.message_id
    }
}

/// Why a message was not composed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum BasicLxmfComposeError {
    /// The timestamp is beyond the range float64 seconds represent per millisecond.
    #[error("timestamp {actual} ms exceeds {maximum} ms")]
    TimestampTooLarge { actual: u64, maximum: u64 },
    /// The fields are not one canonical MessagePack map.
    #[error("fields are not one canonical MessagePack map")]
    InvalidFields,
    /// Length arithmetic overflowed.
    #[error("message length overflows")]
    MessageTooLarge,
    /// The message exceeds one Link packet; Python LXMF would send it as a Resource.
    #[error("message needs {wire_bytes} bytes and must be sent as a Resource")]
    NeedsResource { wire_bytes: usize },
    /// The output cannot hold the message.
    #[error(transparent)]
    OutputTooSmall(#[from] BufferError),
}

/// Compose `destination || source || signature || payload` into `output`.
///
/// The result always fits one Link packet. `output` is unchanged on error.
pub fn compose_basic_direct_lxmf<S: BasicLxmfSigner + ?Sized>(
    message: &BasicLxmf<'_>,
    signer: &S,
    output: &mut [u8],
) -> Result<PreparedBasicLxmf, BasicLxmfComposeError> {
    if message.timestamp_unix_ms > MAX_LXMF_TIMESTAMP_UNIX_MS {
        return Err(BasicLxmfComposeError::TimestampTooLarge {
            actual: message.timestamp_unix_ms,
            maximum: MAX_LXMF_TIMESTAMP_UNIX_MS,
        });
    }
    let fields = match message.fields {
        OutgoingFields::Empty => &EMPTY_FIELDS[..],
        OutgoingFields::Encoded(fields) => {
            validate_fields(fields)?;
            fields
        }
    };
    let payload_len =
        encoded_basic_lxmf_payload_len(message.title.len(), message.content.len(), fields.len())
            .ok_or(BasicLxmfComposeError::MessageTooLarge)?;
    let wire_len = WIRE_HEADER_LENGTH
        .checked_add(payload_len)
        .ok_or(BasicLxmfComposeError::MessageTooLarge)?;
    let selection_content_bytes = payload_len.saturating_sub(SELECTION_OVERHEAD_BYTES);
    if selection_content_bytes > LINK_PACKET_MAX_CONTENT || wire_len > MAX_LINK_PACKET_WIRE_BYTES {
        return Err(BasicLxmfComposeError::NeedsResource {
            wire_bytes: wire_len,
        });
    }
    let available = output.len();
    let Some(output) = output.get_mut(..wire_len) else {
        return Err(BufferError {
            required: wire_len,
            available,
        }
        .into());
    };

    let mut scratch = [0_u8; MAX_LINK_PACKET_WIRE_BYTES];
    let mut cursor = WIRE_HEADER_LENGTH;
    push(&mut scratch, &mut cursor, &[ARRAY_4_MARKER, FLOAT64_MARKER])?;
    let timestamp_seconds = message.timestamp_unix_ms as f64 / MILLISECONDS_PER_SECOND;
    push(
        &mut scratch,
        &mut cursor,
        &timestamp_seconds.to_bits().to_be_bytes(),
    )?;
    push_binary(&mut scratch, &mut cursor, message.title)?;
    push_binary(&mut scratch, &mut cursor, message.content)?;
    push(&mut scratch, &mut cursor, fields)?;
    let payload = &scratch[WIRE_HEADER_LENGTH..wire_len];

    let mut message_hasher = Sha256::new();
    message_hasher.update(message.destination);
    message_hasher.update(message.source);
    message_hasher.update(payload);
    let message_id = LxmfMessageId::new(message_hasher.finalize().into());

    let mut signature_input = [0_u8; SIGNATURE_INPUT_CAPACITY];
    let mut signature_cursor = 0;
    for part in [
        &message.destination[..],
        &message.source[..],
        payload,
        &message_id.as_bytes()[..],
    ] {
        push(&mut signature_input, &mut signature_cursor, part)?;
    }
    let signature = signer.sign_lxmf(&signature_input[..signature_cursor]);

    scratch[..DESTINATION_HASH_LENGTH].copy_from_slice(&message.destination);
    scratch[DESTINATION_HASH_LENGTH..DESTINATION_HASH_LENGTH * 2].copy_from_slice(&message.source);
    scratch[DESTINATION_HASH_LENGTH * 2..WIRE_HEADER_LENGTH].copy_from_slice(&signature);
    output.copy_from_slice(&scratch[..wire_len]);
    Ok(PreparedBasicLxmf {
        wire_len,
        message_id,
    })
}

fn validate_fields(fields: &[u8]) -> Result<(), BasicLxmfComposeError> {
    let limits = WireLimits {
        max_wire_bytes: fields.len(),
        max_value_bytes: fields.len(),
        max_container_items: fields.len(),
        max_total_values: fields.len().saturating_add(1),
        max_scan_steps: fields
            .len()
            .saturating_mul(FIELDS_SCAN_STEPS_PER_BYTE)
            .max(FIELDS_MIN_SCAN_STEPS),
        max_nesting_depth: FIELDS_MAX_NESTING,
    };
    let value = validate_messagepack_value(fields, limits)
        .map_err(|_| BasicLxmfComposeError::InvalidFields)?;
    if value.kind() != MessagePackKind::Map || value.canonicality() != Canonicality::Canonical {
        return Err(BasicLxmfComposeError::InvalidFields);
    }
    Ok(())
}

fn push_binary(
    output: &mut [u8],
    cursor: &mut usize,
    value: &[u8],
) -> Result<(), BasicLxmfComposeError> {
    if let Ok(length) = u8::try_from(value.len()) {
        push(output, cursor, &[0xc4, length])?;
    } else if let Ok(length) = u16::try_from(value.len()) {
        push(output, cursor, &[0xc5])?;
        push(output, cursor, &length.to_be_bytes())?;
    } else if let Ok(length) = u32::try_from(value.len()) {
        push(output, cursor, &[0xc6])?;
        push(output, cursor, &length.to_be_bytes())?;
    } else {
        return Err(BasicLxmfComposeError::MessageTooLarge);
    }
    push(output, cursor, value)
}

fn push(output: &mut [u8], cursor: &mut usize, value: &[u8]) -> Result<(), BasicLxmfComposeError> {
    let end = cursor
        .checked_add(value.len())
        .ok_or(BasicLxmfComposeError::MessageTooLarge)?;
    output
        .get_mut(*cursor..end)
        .ok_or(BasicLxmfComposeError::MessageTooLarge)?
        .copy_from_slice(value);
    *cursor = end;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::{
        compose_basic_direct_lxmf, BasicLxmf, BasicLxmfComposeError, BasicLxmfSigner,
        OutgoingFields,
    };
    use crate::layout::MAX_LINK_PACKET_WIRE_BYTES;
    use crate::message::LxmfMessageId;

    struct FixtureSigner(SigningKey);

    impl BasicLxmfSigner for FixtureSigner {
        fn sign_lxmf(&self, input: &[u8]) -> [u8; 64] {
            self.0.sign(input).to_bytes()
        }
    }

    fn decode_hex<const N: usize>(encoded: &str) -> [u8; N] {
        let bytes = hex::decode(encoded).expect("fixture is hexadecimal");
        bytes.try_into().expect("fixture has exact length")
    }

    fn message<'a>(content: &'a [u8], fields: OutgoingFields<'a>) -> BasicLxmf<'a> {
        BasicLxmf {
            destination: [0x11; 16],
            source: [0x22; 16],
            timestamp_unix_ms: 1_700_000_000_000,
            title: b"",
            content,
            fields,
        }
    }

    #[test]
    fn basic_message_matches_pinned_python_lxmf_exactly() {
        let signer = FixtureSigner(SigningKey::from_bytes(&[0x06; 32]));
        let expected = hex::decode(
            "021e68345db8a80c29d0c2f193baa5f4\
             20f7e44b55b06cff39719106f2bd1fd2\
             cfeaf89e57248baad43791a115345482f6b54b6e90aa0d02b5d8eddad1dc6a6\
             a323ec74921c618ae95e69153e9645db6f223d5d387db37ae23f58ef1f0560700\
             94cb41d954fc40000000c4094772656574696e6773\
             c41648656c6c6f2066726f6d20507974686f6e204c584d4680",
        )
        .expect("Python vector is hexadecimal");
        let mut output = [0_u8; MAX_LINK_PACKET_WIRE_BYTES];
        let prepared = compose_basic_direct_lxmf(
            &BasicLxmf {
                destination: decode_hex("021e68345db8a80c29d0c2f193baa5f4"),
                source: decode_hex("20f7e44b55b06cff39719106f2bd1fd2"),
                timestamp_unix_ms: 1_700_000_000_000,
                title: b"Greetings",
                content: b"Hello from Python LXMF",
                fields: OutgoingFields::Empty,
            },
            &signer,
            &mut output,
        )
        .expect("basic message composes");

        assert_eq!(&output[..prepared.wire_len()], expected);
        assert_eq!(
            prepared.message_id(),
            LxmfMessageId::new(decode_hex(
                "c00af1f9ba72e66d4b9a41fbe76a55d6bbb1c8dfb9271f0cf660ed101e174c96"
            ))
        );
    }

    #[test]
    fn link_packet_holds_319_content_bytes_and_refuses_320_without_writing() {
        let signer = FixtureSigner(SigningKey::from_bytes(&[0x06; 32]));
        let mut accepted = [0_u8; MAX_LINK_PACKET_WIRE_BYTES];
        let prepared = compose_basic_direct_lxmf(
            &message(&[0x42; 319], OutgoingFields::Empty),
            &signer,
            &mut accepted,
        )
        .expect("319 content bytes fit one Link packet");
        assert_eq!(prepared.wire_len(), 431);

        let mut output = [0xa5_u8; MAX_LINK_PACKET_WIRE_BYTES];
        let before = output;
        assert_eq!(
            compose_basic_direct_lxmf(
                &message(&[0x42; 320], OutgoingFields::Empty),
                &signer,
                &mut output
            ),
            Err(BasicLxmfComposeError::NeedsResource { wire_bytes: 432 })
        );
        assert_eq!(output, before);
    }

    #[test]
    fn refuses_noncanonical_or_non_map_fields() {
        let signer = FixtureSigner(SigningKey::from_bytes(&[0x06; 32]));
        let mut output = [0_u8; MAX_LINK_PACKET_WIRE_BYTES];
        for fields in [&[0x90][..], &[0xde, 0x00, 0x00][..]] {
            assert_eq!(
                compose_basic_direct_lxmf(
                    &message(b"", OutgoingFields::Encoded(fields)),
                    &signer,
                    &mut output
                ),
                Err(BasicLxmfComposeError::InvalidFields)
            );
        }
    }
}
