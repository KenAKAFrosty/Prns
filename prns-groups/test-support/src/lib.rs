//! Fixtures shared by the prns-groups integration tests and examples. A fixture
//! that cannot be built is a broken test, so these helpers panic.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(feature = "client")]
pub mod harness;
#[cfg(feature = "client")]
pub mod telemetry;
pub mod wire;
