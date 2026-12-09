//! Python LXMF proof-of-work stamps (`LXStamper`, regular message workblock).

use hkdf::Hkdf;
use sha2::{Digest, Sha256};

use crate::layout::POW_STAMP_LENGTH;
use crate::message::LxmfMessageId;

use super::RequiredStampCost;

/// HKDF expansion rounds in a regular-message workblock (`LXStamper.WORKBLOCK_EXPAND_ROUNDS`).
pub const POW_EXPAND_ROUNDS: usize = 3_000;

const WORKBLOCK_FRAGMENT_BYTES: usize = 256;
const DIGEST_BITS: u16 = 256;

/// The CPU work a caller authorizes for one proof-of-work validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowBudget {
    /// Maximum HKDF expansion rounds. Validation needs [`POW_EXPAND_ROUNDS`].
    pub max_expand_rounds: usize,
}

/// Outcome of a proof-of-work calculation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampValidation {
    /// The digest is at or below Python's inclusive target for the required cost.
    MeetsCost {
        /// Leading zero bits of the digest.
        value: u16,
    },
    /// The digest is above the target.
    BelowCost {
        /// Leading zero bits of the digest.
        value: u16,
    },
}

/// Failure before a stamp could be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StampError {
    /// The budget does not cover the protocol's expansion rounds.
    #[error("proof-of-work validation needs {required} expansion rounds; {authorized} authorized")]
    BudgetExceeded { required: usize, authorized: usize },
    /// HKDF refused the fixed fragment size.
    #[error("HKDF expansion failed")]
    KdfFailure,
}

/// Validate a 32-byte proof-of-work stamp without materializing the 768,000-byte workblock.
///
/// Each 256-byte HKDF fragment is streamed into the final SHA-256 state.
pub fn validate_pow_stamp(
    stamp: &[u8; POW_STAMP_LENGTH],
    message_id: &LxmfMessageId,
    target_cost: RequiredStampCost,
    budget: PowBudget,
) -> Result<StampValidation, StampError> {
    if budget.max_expand_rounds < POW_EXPAND_ROUNDS {
        return Err(StampError::BudgetExceeded {
            required: POW_EXPAND_ROUNDS,
            authorized: budget.max_expand_rounds,
        });
    }

    let mut workblock_hash = Sha256::new();
    for round in 0..POW_EXPAND_ROUNDS {
        let mut salt_hash = Sha256::new();
        salt_hash.update(message_id.as_bytes());
        let (encoded_round, encoded_length) = encode_msgpack_uint(round as u64);
        salt_hash.update(&encoded_round[..encoded_length]);
        let salt: [u8; 32] = salt_hash.finalize().into();

        let hkdf = Hkdf::<Sha256>::new(Some(&salt), message_id.as_bytes());
        let mut fragment = [0_u8; WORKBLOCK_FRAGMENT_BYTES];
        hkdf.expand(&[], &mut fragment)
            .map_err(|_| StampError::KdfFailure)?;
        workblock_hash.update(fragment);
    }
    workblock_hash.update(stamp);
    let digest: [u8; 32] = workblock_hash.finalize().into();
    let value = leading_zero_bits(&digest);
    if meets_python_target(&digest, target_cost) {
        Ok(StampValidation::MeetsCost { value })
    } else {
        Ok(StampValidation::BelowCost { value })
    }
}

/// Python compares the digest as an integer with `1 << (256 - cost)`, inclusively.
fn meets_python_target(digest: &[u8; 32], target_cost: RequiredStampCost) -> bool {
    let target_bit = usize::from(target_cost.get() - 1);
    let mut target = [0_u8; 32];
    target[target_bit / 8] = 0x80 >> (target_bit % 8);
    digest <= &target
}

fn leading_zero_bits(digest: &[u8; 32]) -> u16 {
    let mut value = 0_u16;
    for byte in digest {
        if *byte != 0 {
            return value + byte.leading_zeros() as u16;
        }
        value += 8;
    }
    DIGEST_BITS
}

fn encode_msgpack_uint(value: u64) -> ([u8; 9], usize) {
    let mut encoded = [0_u8; 9];
    let length = if value < 128 {
        encoded[0] = value as u8;
        1
    } else if value < 256 {
        encoded[0] = 0xcc;
        encoded[1] = value as u8;
        2
    } else if value < 65_536 {
        encoded[0] = 0xcd;
        encoded[1..3].copy_from_slice(&(value as u16).to_be_bytes());
        3
    } else if value < 4_294_967_296 {
        encoded[0] = 0xce;
        encoded[1..5].copy_from_slice(&(value as u32).to_be_bytes());
        5
    } else {
        encoded[0] = 0xcf;
        encoded[1..9].copy_from_slice(&value.to_be_bytes());
        9
    };
    (encoded, length)
}

#[cfg(test)]
mod tests {
    use super::{encode_msgpack_uint, leading_zero_bits, meets_python_target, RequiredStampCost};

    fn cost(value: u16) -> RequiredStampCost {
        RequiredStampCost::new(value).expect("cost in range")
    }

    #[test]
    fn round_encoding_matches_python_width_boundaries() {
        for (value, expected) in [
            (0, &[0x00][..]),
            (127, &[0x7f][..]),
            (128, &[0xcc, 0x80][..]),
            (255, &[0xcc, 0xff][..]),
            (256, &[0xcd, 0x01, 0x00][..]),
            (65_535, &[0xcd, 0xff, 0xff][..]),
            (65_536, &[0xce, 0x00, 0x01, 0x00, 0x00][..]),
        ] {
            let (encoded, length) = encode_msgpack_uint(value);
            assert_eq!(&encoded[..length], expected);
        }
    }

    #[test]
    fn python_target_is_inclusive_at_boundary() {
        let mut equal_cost_eight = [0_u8; 32];
        equal_cost_eight[0] = 0x01;
        assert!(meets_python_target(&equal_cost_eight, cost(8)));
        assert!(!meets_python_target(&equal_cost_eight, cost(9)));
        assert!(meets_python_target(&[0x7f; 32], cost(1)));
        assert!(!meets_python_target(&[0xff; 32], cost(1)));
    }

    #[test]
    fn leading_zero_bits_counts_an_all_zero_digest_fully() {
        assert_eq!(leading_zero_bits(&[0; 32]), 256);
        assert_eq!(leading_zero_bits(&[0x0f; 32]), 4);
    }
}
