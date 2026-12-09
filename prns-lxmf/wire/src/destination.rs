//! Naming of the `lxmf.delivery` destination.

use sha2::{Digest, Sha256};

use crate::layout::{DESTINATION_HASH_LENGTH, IDENTITY_PUBLIC_KEY_LENGTH};

/// Reticulum application name of an LXMF delivery destination.
pub const LXMF_APP_NAME: &str = "lxmf";
/// Reticulum aspects of an LXMF delivery destination.
pub const LXMF_DELIVERY_ASPECTS: &[&str] = &["delivery"];
/// `SHA-256("lxmf.delivery")[..10]`, the RNS name hash of the delivery destination.
pub const LXMF_DELIVERY_NAME_HASH: [u8; 10] =
    [0x6e, 0xc6, 0x0b, 0xc3, 0x18, 0xe2, 0xc0, 0xf0, 0xd9, 0x08];

/// Derive the `lxmf.delivery` destination hash of an RNS identity public key.
pub fn lxmf_delivery_destination_hash(
    public_key: &[u8; IDENTITY_PUBLIC_KEY_LENGTH],
) -> [u8; DESTINATION_HASH_LENGTH] {
    let identity_hash = Sha256::digest(public_key);
    let mut hasher = Sha256::new();
    hasher.update(LXMF_DELIVERY_NAME_HASH);
    hasher.update(&identity_hash[..DESTINATION_HASH_LENGTH]);
    let digest: [u8; 32] = hasher.finalize().into();
    let mut destination = [0_u8; DESTINATION_HASH_LENGTH];
    destination.copy_from_slice(&digest[..DESTINATION_HASH_LENGTH]);
    destination
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::LXMF_DELIVERY_NAME_HASH;

    #[test]
    fn name_hash_is_the_dotted_application_name_digest() {
        let digest = Sha256::digest(b"lxmf.delivery");
        assert_eq!(&digest[..10], &LXMF_DELIVERY_NAME_HASH[..]);
    }
}
