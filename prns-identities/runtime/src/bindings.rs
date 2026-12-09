//! UniFFI conversions for the runtime's value types.
use crate::announce::Millis;
use std::vec::Vec;

type IdentityMillis = Millis;
uniffi::custom_type!(IdentityMillis, u64, {
    lower: |value| value.as_u64(),
    try_lift: |value| Ok(Millis::new(value)),
});
