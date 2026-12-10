//! PRNS Chat's native image. It links the service runtime bindings and every
//! binding crate they use into one library, and adds the app's own functions:
//! creating and opening the installation, resetting it, and importing the
//! phone's identity.
#![forbid(unsafe_code)]

pub mod bootstrap;
pub mod policy;
mod remote_control;

uniffi::setup_scaffolding!();
prns_service_runtime_uniffi::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::host::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::identities::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::identity::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::identity_core::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::identity_runtime::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::group::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::group_core::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::group_service::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::group_store_redb::uniffi_reexport_scaffolding!();
prns_service_runtime_uniffi::identities::contact_card::uniffi_reexport_scaffolding!();

/// The version of what the app's exported functions mean. UniFFI's checksums
/// catch signature changes; bump this when a function keeps its signature but
/// changes its behaviour. The binding generator reads this constant and makes
/// the TypeScript bindings refuse an image with another version.
pub const APP_API_VERSION: u32 = 4;

#[uniffi::export]
pub fn app_api_version() -> u32 {
    // Keeps the SDK's name-bound JNI exports in this image, even under LTO.
    #[cfg(target_os = "android")]
    prns_expo_android::ensure_linked();
    APP_API_VERSION
}
