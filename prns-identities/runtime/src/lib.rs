//! Runtime ownership of each local identity's services: activation, admission
//! of work, and quiescence.
//!
//! The caller keeps [`RuntimeState`] across [`Controller`] recreation and holds
//! one exclusive gate across every controller call and the dispatch it
//! authorizes. This crate owns no executor, allocator, key material, host or
//! interface. Drivers must check a [`Scope`] when the work runs, not only when
//! it is submitted.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "uniffi-bindings")]
extern crate std;
#[cfg(feature = "uniffi-bindings")]
uniffi::setup_scaffolding!();

pub mod announce;
#[cfg(feature = "uniffi-bindings")]
mod bindings;
pub mod configuration;
mod controller;
mod model;

pub use controller::{Authority, Controller};
pub use model::{
    ActivationPlan, ActivationReceipt, Budget, Capabilities, Error, Evidence, Fault, MutationId,
    MutationLease, NetworkPermit, OwnerToken, Phase, PreparedService, Progress, QuiescedService,
    QuiescenceEvidence, QuiescenceReceipt, ReleasedIdentity, Resources, RuntimeState, Scope,
    ScopedDriver, ServicePlan, Settlement, Step, TerminationToken,
};
