//! Binding a sender's public key to its source hash and verifying the message signature.

use core::fmt;

use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{Signature, VerifyingKey};
use subtle::ConstantTimeEq;

use crate::destination::lxmf_delivery_destination_hash;
use crate::layout::{DESTINATION_HASH_LENGTH, IDENTITY_PUBLIC_KEY_LENGTH};
use crate::message::MessageView;

const ED25519_POINT_LENGTH: usize = 32;

/// Failure binding a public key or verifying a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    /// The public key does not derive the message's source hash.
    #[error("public key does not derive the LXMF source hash")]
    SourceHashMismatch,
    /// The Ed25519 half of the public key is not a valid point encoding.
    #[error("invalid Ed25519 public key")]
    InvalidPublicKey,
    /// The Ed25519 public key is not a non-identity point of prime order.
    #[error("Ed25519 public key is not of prime order")]
    NonPrimeOrderPublicKey,
    /// The signature's R component is not a valid point encoding.
    #[error("invalid Ed25519 signature point")]
    InvalidSignaturePoint,
    /// The signature's R component is not a non-identity point of prime order.
    #[error("Ed25519 signature point is not of prime order")]
    NonPrimeOrderSignaturePoint,
    /// Ed25519 verification failed.
    #[error("LXMF signature does not verify")]
    InvalidSignature,
}

/// A public key proven to derive one `lxmf.delivery` source hash.
pub struct BoundSourceIdentity<'a> {
    public_key: &'a [u8; IDENTITY_PUBLIC_KEY_LENGTH],
    destination_hash: [u8; DESTINATION_HASH_LENGTH],
    verifying_key: VerifyingKey,
}

impl<'a> BoundSourceIdentity<'a> {
    fn new(
        public_key: &'a [u8; IDENTITY_PUBLIC_KEY_LENGTH],
        source_hash: &[u8; DESTINATION_HASH_LENGTH],
    ) -> Result<Self, SignatureError> {
        let destination_hash = lxmf_delivery_destination_hash(public_key);
        if destination_hash.ct_eq(source_hash).unwrap_u8() != 1 {
            return Err(SignatureError::SourceHashMismatch);
        }
        let (_, signing_bytes) = public_key.split_at(ED25519_POINT_LENGTH);
        let signing_bytes: &[u8; ED25519_POINT_LENGTH] = signing_bytes
            .try_into()
            .map_err(|_| SignatureError::InvalidPublicKey)?;
        match require_prime_order_point(signing_bytes) {
            Ok(()) => {}
            Err(PointError::InvalidEncoding) => return Err(SignatureError::InvalidPublicKey),
            Err(PointError::NotPrimeOrder) => return Err(SignatureError::NonPrimeOrderPublicKey),
        }
        let verifying_key = VerifyingKey::from_bytes(signing_bytes)
            .map_err(|_| SignatureError::InvalidPublicKey)?;
        Ok(Self {
            public_key,
            destination_hash,
            verifying_key,
        })
    }

    /// The bound public key.
    pub const fn public_key(&self) -> &'a [u8; IDENTITY_PUBLIC_KEY_LENGTH] {
        self.public_key
    }

    /// The `lxmf.delivery` destination hash the key derives.
    pub const fn destination_hash(&self) -> &[u8; DESTINATION_HASH_LENGTH] {
        &self.destination_hash
    }
}

impl fmt::Debug for BoundSourceIdentity<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BoundSourceIdentity")
            .field("destination_hash", &self.destination_hash)
            .finish()
    }
}

/// A message whose source binding and Ed25519 signature were verified.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SignatureVerifiedMessage<'a> {
    message: MessageView<'a>,
}

impl<'a> SignatureVerifiedMessage<'a> {
    /// The authenticated message.
    pub const fn message(self) -> MessageView<'a> {
        self.message
    }
}

impl fmt::Debug for SignatureVerifiedMessage<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignatureVerifiedMessage")
            .field("message", &self.message)
            .finish()
    }
}

impl<'a> MessageView<'a> {
    /// Bind the sender's announced public key to this message's source hash.
    pub fn bind_source_identity<'key>(
        self,
        public_key: &'key [u8; IDENTITY_PUBLIC_KEY_LENGTH],
    ) -> Result<BoundSourceIdentity<'key>, SignatureError> {
        BoundSourceIdentity::new(public_key, self.source_hash())
    }

    /// Verify the signature with a key bound to this message's source hash.
    ///
    /// Keys and signature points outside the prime-order subgroup are refused
    /// before verification.
    pub fn verify_signature(
        self,
        source: &BoundSourceIdentity<'_>,
    ) -> Result<SignatureVerifiedMessage<'a>, SignatureError> {
        if source
            .destination_hash
            .ct_eq(self.source_hash())
            .unwrap_u8()
            != 1
        {
            return Err(SignatureError::SourceHashMismatch);
        }
        let signature = Signature::from_bytes(self.signature());
        let point: &[u8; ED25519_POINT_LENGTH] = self
            .signature()
            .first_chunk()
            .ok_or(SignatureError::InvalidSignaturePoint)?;
        match require_prime_order_point(point) {
            Ok(()) => {}
            Err(PointError::InvalidEncoding) => return Err(SignatureError::InvalidSignaturePoint),
            Err(PointError::NotPrimeOrder) => {
                return Err(SignatureError::NonPrimeOrderSignaturePoint)
            }
        }
        let mut verifier = source
            .verifying_key
            .verify_stream(&signature)
            .map_err(|_| SignatureError::InvalidSignature)?;
        verifier.update(self.destination_hash());
        verifier.update(self.source_hash());
        for part in self.payload().unstamped_parts() {
            verifier.update(part);
        }
        verifier.update(self.message_id().as_bytes());
        verifier
            .finalize_and_verify()
            .map_err(|_| SignatureError::InvalidSignature)?;
        Ok(SignatureVerifiedMessage { message: self })
    }
}

enum PointError {
    InvalidEncoding,
    NotPrimeOrder,
}

fn require_prime_order_point(encoded: &[u8; ED25519_POINT_LENGTH]) -> Result<(), PointError> {
    let point = CompressedEdwardsY(*encoded)
        .decompress()
        .ok_or(PointError::InvalidEncoding)?;
    if point.is_small_order() || !point.is_torsion_free() {
        return Err(PointError::NotPrimeOrder);
    }
    Ok(())
}
