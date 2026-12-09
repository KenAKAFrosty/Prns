//! UniFFI conversions for the core value types. They carry no domain behaviour
//! and no secret material.
use crate::{ApiError, BoundedText, CommandDigest, IdentityHash, KeyReference, ServiceId};
use crate::{LOCAL_LABEL_BYTES, PUBLISHED_NAME_BYTES};
use std::{string::String, vec::Vec};

// Catalog incarnations, identity IDs and tokens share one byte representation.
// The coordinator checks their meaning after lifting.
type IdentityIncarnation = [u8; 16];
uniffi::custom_type!(IdentityIncarnation, Vec<u8>, {
    remote,
    lower: |value| value.to_vec(),
    try_lift: |value| Ok(value.try_into().map_err(|_| ApiError::InvalidInput)?),
});
type IdentityKeyReference = KeyReference;
uniffi::custom_type!(IdentityKeyReference, Vec<u8>, {
    lower: |value| value.as_bytes().to_vec(),
    try_lift: |value| Ok(KeyReference::from_bytes(value.try_into().map_err(|_| ApiError::InvalidInput)?)),
});
type IdentityPublicHash = IdentityHash;
uniffi::custom_type!(IdentityPublicHash, Vec<u8>, {
    remote,
    lower: |value| value.as_bytes().to_vec(),
    try_lift: |value| Ok(IdentityHash::new(value.try_into().map_err(|_| ApiError::InvalidInput)?)),
});
type IdentityCommandDigest = CommandDigest;
uniffi::custom_type!(IdentityCommandDigest, Vec<u8>, {
    lower: |value| value.0.to_vec(),
    try_lift: |value| Ok(CommandDigest(value.try_into().map_err(|_| ApiError::InvalidInput)?)),
});
type IdentityServiceId = ServiceId;
uniffi::custom_type!(IdentityServiceId, u32, {
    lower: |value| value.0,
    try_lift: |value| Ok(ServiceId(value)),
});
type IdentityLocalLabel = BoundedText<LOCAL_LABEL_BYTES>;
uniffi::custom_type!(IdentityLocalLabel, String, {
    lower: |value| value.as_str().into(),
    try_lift: |value| Ok(BoundedText::new(&value).map_err(ApiError::from)?),
});
type IdentityPublishedName = BoundedText<PUBLISHED_NAME_BYTES>;
uniffi::custom_type!(IdentityPublishedName, String, {
    lower: |value| value.as_str().into(),
    try_lift: |value| Ok(BoundedText::new(&value).map_err(ApiError::from)?),
});
