//! The local signing identity and its `lxmf.delivery` address.

use personal_rns::identity::{PrivateIdentityMaterial, IDENTITY_SECRET_KEY_LEN};
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::{
    lxmf_delivery_destination_hash, BasicLxmfSigner, IDENTITY_PUBLIC_KEY_LENGTH, SIGNATURE_LENGTH,
};

/// The identity that signs outgoing messages, and the `lxmf.delivery`
/// destination derived from it.
pub struct LocalLxmfIdentity {
    material: PrivateIdentityMaterial,
    destination: DestinationHash,
}

impl LocalLxmfIdentity {
    /// Derive the identity and its destination from a Reticulum identity secret.
    #[must_use]
    pub fn from_secret_bytes(secret: &[u8; IDENTITY_SECRET_KEY_LEN]) -> Self {
        let material = PrivateIdentityMaterial::from_bytes(*secret);
        let destination =
            DestinationHash::new(lxmf_delivery_destination_hash(material.public().as_bytes()));
        Self {
            material,
            destination,
        }
    }

    /// The local `lxmf.delivery` destination.
    #[must_use]
    pub const fn destination(&self) -> DestinationHash {
        self.destination
    }

    /// The public key peers verify signatures with.
    #[must_use]
    pub fn public_key(&self) -> [u8; IDENTITY_PUBLIC_KEY_LENGTH] {
        *self.material.public().as_bytes()
    }
}

impl BasicLxmfSigner for LocalLxmfIdentity {
    fn sign_lxmf(&self, input: &[u8]) -> [u8; SIGNATURE_LENGTH] {
        self.material.sign(input).0
    }
}
