//! UniFFI conversions for types the bindings pass as bytes or integers.
use prns_identities_core::{ApiError, IdentityHash};

uniffi::use_remote_type!(prns_identities_core::IdentityHash);
type IdentityCreationIncarnation = [u8; 16];
uniffi::custom_type!(IdentityCreationIncarnation, Vec<u8>, {
    remote,
    lower: |value| value.to_vec(),
    try_lift: |value| Ok(value.try_into().map_err(|_| ApiError::InvalidInput)?),
});
type IdentityRequestNonce = [u8; 32];
uniffi::custom_type!(IdentityRequestNonce, Vec<u8>, {
    remote,
    lower: |value| value.to_vec(),
    try_lift: |value| Ok(value.try_into().map_err(|_| ApiError::InvalidInput)?),
});

// Foreign callers pass an integer, checked before the owner touches the
// filesystem.
type IdentityQueueCapacity = std::num::NonZeroUsize;
uniffi::custom_type!(IdentityQueueCapacity, u64, {
    remote,
    lower: |value| value.get() as u64,
    try_lift: |value| Ok(usize::try_from(value).ok()
        .and_then(std::num::NonZeroUsize::new).ok_or(ApiError::InvalidOptions)?),
});

#[cfg(feature = "contact-card")]
mod contact_card {
    use crate::contact_card::ServiceNameHash;
    use prns_identities_core::ApiError;
    uniffi::custom_type!(ServiceNameHash, Vec<u8>, {
        remote,
        lower: |value| value.to_vec(),
        try_lift: |value| Ok(value.try_into().map_err(|_| ApiError::InvalidInput)?),
    });
}
