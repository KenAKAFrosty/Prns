#![forbid(unsafe_code)]

//! The default native image of `personal-rns-expo`: the shared host bindings
//! plus, on Android, the SDK's JNI transport adapter.
pub use prns_host_uniffi::*;
uniffi::setup_scaffolding!();

// Referencing the metadata-bearing host exports prevents dead stripping of the namespace.
#[uniffi::export]
pub fn host_binding_contract() -> prns_host_uniffi::HostBindingContract {
    #[cfg(target_os = "android")]
    prns_expo_android::ensure_linked();
    prns_host_uniffi::binding_contract()
}
