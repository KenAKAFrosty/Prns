//! The installation through the registry's public API: creating, opening,
//! stopping, resetting and importing the phone's identity.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

mod lifecycle;
mod provisioning;
mod reset;
