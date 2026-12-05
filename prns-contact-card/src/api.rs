//! Owned versions of the card functions, for callers with an allocator.
//!
//! Each function calls the same bounded codec as the borrowed API.

use alloc::{string::String, vec::Vec};

use crate::CardError;

/// Public fields of a card whose framing and signature were verified.
///
/// Constructing this record yourself is not evidence of verification.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
pub struct ContactCardClaims {
    pub public_identity: Vec<u8>,
    pub service_name_hash: Vec<u8>,
    pub display_name: String,
    pub identity_hash: Vec<u8>,
    pub destination_hash: Vec<u8>,
}

/// Verify canonical public bytes before allocating their bounded projection.
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
pub fn verify_contact_card(wire: Vec<u8>) -> Result<ContactCardClaims, CardError> {
    let verified = crate::verify(&wire)?;
    Ok(ContactCardClaims {
        public_identity: verified.public_identity().to_vec(),
        service_name_hash: verified.service_name_hash().to_vec(),
        display_name: String::from(verified.display_name().as_str()),
        identity_hash: verified.identity_hash().to_vec(),
        destination_hash: verified.destination_hash().to_vec(),
    })
}

/// Derive Reticulum's service name hash from a fully qualified dotted name.
#[must_use]
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
pub fn service_name_hash(dotted_name: String) -> Vec<u8> {
    crate::service_name_hash(&dotted_name).to_vec()
}

/// Encode a card as a URI. This does not verify the signature.
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
pub fn encode_contact_card_uri(wire: Vec<u8>) -> Result<String, crate::TokenError> {
    let mut output = [0; crate::MAX_URI_BYTES];
    let length = crate::encode_uri(&wire, &mut output)?;
    String::from_utf8(output[..length].to_vec()).map_err(|_| crate::TokenError::InvalidCharacter)
}

/// Decode a card URI exactly as written, without URL normalization.
///
/// Verify the returned bytes with [`verify_contact_card`] before using them.
#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
pub fn decode_contact_card_uri(uri: String) -> Result<Vec<u8>, crate::TokenError> {
    let mut output = [0; crate::MAX_CARD_BYTES];
    let length = crate::decode_uri(&uri, &mut output)?;
    Ok(output[..length].to_vec())
}
