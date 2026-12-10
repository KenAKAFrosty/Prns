//! The library that Swift and Kotlin load. It re-exports the scaffolding of
//! `prns-identities-uniffi`, and of `prns-contact-card` with `contact-card`.
#![forbid(unsafe_code)]

prns_identities_uniffi::uniffi_reexport_scaffolding!();

#[cfg(feature = "contact-card")]
prns_identities_uniffi::contact_card::uniffi_reexport_scaffolding!();
