#![forbid(unsafe_code)]

//! Generated value transport and the thin UniFFI facade for the shared PRNS host.
uniffi::setup_scaffolding!();

#[path = "transport.generated.rs"]
pub mod transport;

#[path = "remote_control.generated.rs"]
pub mod remote_control;

mod inspection;
pub use inspection::*;

mod facade;
pub use facade::*;

mod platform;
pub use platform::*;

mod remote_operations;
pub use remote_operations::RemoteControlOperations;

