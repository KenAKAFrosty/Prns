//! Tests of `prns_identities::owned`, the catalog owner.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

mod commands;
#[cfg(feature = "contact-card")]
mod contact_card;
mod dispatch;
mod effects;
mod lifecycle;
mod sensor;
mod support;
