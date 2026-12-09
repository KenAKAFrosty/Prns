use super::admission::RecoveryAdmission;
use super::dispatch::DispatchLease;
use crate::DirectoryLock;
use prns_core::identity::PrivateIdentityMaterial;
use prns_identities_core as core;
use prns_identities_runtime::{self as runtime, Evidence, Progress, Scope};
use std::sync::Arc;
use std::task::Waker;

/// A handle to an active identity's private key, given to the driver by
/// `Driver::bind_key`. While any copy exists, the owner keeps the store's
/// directory lock and `close` stays pending, even after a driver panic.
pub struct CatalogKeyLease {
    inner: Arc<Key>,
    _notify: Notify,
}
struct Notify(Waker);
impl Drop for Notify {
    fn drop(&mut self) {
        self.0.wake_by_ref();
    }
}
pub(super) struct Key {
    pub material: PrivateIdentityMaterial,
    pub wake: Waker,
    // Declared after `material` so the key is dropped before the lock.
    pub _lock: Arc<DirectoryLock>,
}
impl Clone for CatalogKeyLease {
    fn clone(&self) -> Self {
        Self::new(self.inner.clone())
    }
}
impl CatalogKeyLease {
    pub(super) fn new(inner: Arc<Key>) -> Self {
        let notify = Notify(inner.wake.clone());
        Self {
            inner,
            _notify: notify,
        }
    }
    pub fn material(&self) -> &PrivateIdentityMaterial {
        &self.inner.material
    }
    /// Sign a contact card for `service` with this key. Signing does not
    /// register the service or send anything.
    #[cfg(feature = "contact-card")]
    pub fn contact_card(
        &self,
        service: crate::contact_card::ServiceNameHash,
        display_name: &str,
    ) -> Result<Vec<u8>, crate::contact_card::IssueError> {
        crate::contact_card::issue(self.material(), service, display_name)
    }
}

/// The services an [`super::Owner`] activates for its identities.
///
/// The owner calls the `runtime::ScopedDriver` steps on its worker. A step
/// that returns `Progress::Pending` keeps its in-flight work and result in the
/// driver, wakes the waker the factory received when the work can continue,
/// and must not repeat a side effect it already committed when called again.
/// Start new effects only inside those steps, never from the factory, from
/// `bind_key`, or from a task of your own; do not move a borrowed controller
/// or store into a future.
///
/// Cleanup steps keep in-flight effects, and the keys they use, until those
/// effects finish, including effects started under an earlier activation.
/// Every task or resource that outlives a step and acts for an identity holds
/// a [`CatalogKeyLease`], even if it never signs, so the owner cannot release
/// the store while it runs. `release_identity` succeeding states that those
/// uses have ended.
pub trait Driver<const SERVICES: usize>:
    runtime::ScopedDriver<SERVICES>
    + runtime::configuration::ServiceInitializer<
        Error = <Self as runtime::ScopedDriver<SERVICES>>::Error,
    >
{
    /// Poll read-only work, such as completions of effects the driver already
    /// owns. Wake the context's waker to be polled again. This hook may not
    /// start mutations or activations. It must not block or call into
    /// application code.
    fn poll_observations(&mut self, _context: &mut std::task::Context<'_>) {}

    /// Settle permits for effects the driver already started, before the
    /// owner advances any identity, including while closing. `admission` can
    /// only check and settle permits the driver holds. Keep a permit and its
    /// key until the effect's outcome is known, and wake the context's waker
    /// when it is. It must not block or call into application code.
    fn poll_recovery(
        &mut self,
        _context: &mut std::task::Context<'_>,
        _admission: &mut dyn RecoveryAdmission,
    ) {
    }

    /// Receive the dispatch lease for one activation. It starts closed and
    /// opens when the activation is confirmed. Check it before dispatching
    /// work from another thread; it does not replace admission.
    fn bind_dispatch(&mut self, _owner: runtime::OwnerToken, _lease: DispatchLease) {}

    /// Reject metadata the driver's services cannot publish, before an
    /// identity is created or its metadata is changed. Must not have effects.
    fn validate_metadata(&self, _metadata: core::Metadata) -> Result<(), core::Fault> {
        Ok(())
    }

    /// The identity's saved metadata, given on activation and after each
    /// change. Never publish the local label. This does not permit sending
    /// anything.
    fn bind_metadata(
        &mut self,
        _owner: runtime::OwnerToken,
        _identity: core::IdentityReference,
        _metadata: core::Metadata,
    ) {
    }

    /// Called once per service after an activation is confirmed. Keep the
    /// permit with the service's work and use this exact permit later, not a
    /// newer one. Only store state or wake work here; acquire resources in the
    /// scoped steps.
    fn dispatch_opened(&mut self, _permit: runtime::NetworkPermit) {}

    fn activation_plan(
        &self,
        identity: &core::IdentityRecord<SERVICES>,
    ) -> Result<runtime::ActivationPlan<SERVICES>, <Self as runtime::ScopedDriver<SERVICES>>::Error>;
    fn dependencies(
        &mut self,
        identity: core::IdentityReference,
        services: core::ServiceSet<SERVICES>,
    ) -> Result<core::DependencyReport<SERVICES>, <Self as runtime::ScopedDriver<SERVICES>>::Error>;
    fn bind_key(&mut self, owner: runtime::OwnerToken, key: CatalogKeyLease);
    fn classify_failure(
        &self,
        error: &<Self as runtime::ScopedDriver<SERVICES>>::Error,
    ) -> core::ServiceFailure;
}

/// A driver with no services. Activating an identity that lists a service
/// fails with `runtime::Fault::UnsupportedService`.
#[derive(Default)]
pub struct IdentityOnly;
impl<const SERVICES: usize> Driver<SERVICES> for IdentityOnly {
    fn activation_plan(
        &self,
        identity: &core::IdentityRecord<SERVICES>,
    ) -> Result<runtime::ActivationPlan<SERVICES>, runtime::Fault> {
        if identity.services.iter().next().is_some() {
            return Err(runtime::Fault::UnsupportedService);
        }
        runtime::ActivationPlan::new(
            runtime::Resources {
                held_keys: 1,
                ..runtime::Resources::ZERO
            },
            &[],
        )
    }
    fn dependencies(
        &mut self,
        _: core::IdentityReference,
        services: core::ServiceSet<SERVICES>,
    ) -> Result<core::DependencyReport<SERVICES>, runtime::Fault> {
        if services.iter().next().is_some() {
            return Err(runtime::Fault::UnsupportedService);
        }
        Ok(core::DependencyReport::empty())
    }
    fn bind_key(&mut self, _: runtime::OwnerToken, _: CatalogKeyLease) {}
    fn classify_failure(&self, _: &runtime::Fault) -> core::ServiceFailure {
        core::ServiceFailure::Unavailable(0)
    }
}
impl runtime::configuration::ServiceInitializer for IdentityOnly {
    type Error = runtime::Fault;
    fn initialize_service(
        &mut self,
        _: core::EffectTicket,
        _: core::IdentityGuard,
        _: core::KeyReference,
        _: core::ServiceId,
    ) -> Result<core::InitializedService, Self::Error> {
        Err(runtime::Fault::UnsupportedService)
    }
}
impl<const SERVICES: usize> runtime::ScopedDriver<SERVICES> for IdentityOnly {
    type Error = runtime::Fault;
    fn preflight(
        &mut self,
        scope: Scope,
        plan: &runtime::ActivationPlan<SERVICES>,
    ) -> Result<Progress<Evidence<runtime::Resources>>, Self::Error> {
        Ok(Progress::Complete(Evidence {
            scope,
            value: plan.total()?,
        }))
    }
    fn prepare_service(
        &mut self,
        _: Scope,
        _: core::KeyReference,
        _: runtime::ServicePlan,
    ) -> Result<Progress<Evidence<runtime::PreparedService>>, Self::Error> {
        Err(runtime::Fault::UnsupportedService)
    }
    fn activate_service(
        &mut self,
        _: Scope,
        _: runtime::ServicePlan,
    ) -> Result<Progress<Evidence<()>>, Self::Error> {
        Err(runtime::Fault::UnsupportedService)
    }
    fn fence_previous_workers(
        &mut self,
        scope: Scope,
    ) -> Result<Progress<Evidence<bool>>, Self::Error> {
        Ok(Progress::Complete(Evidence { scope, value: true }))
    }
    fn quiesce_service(
        &mut self,
        _: Scope,
        _: runtime::ServicePlan,
    ) -> Result<Progress<Evidence<runtime::QuiescedService>>, Self::Error> {
        Err(runtime::Fault::UnsupportedService)
    }
    fn release_identity(
        &mut self,
        scope: Scope,
    ) -> Result<Progress<Evidence<runtime::ReleasedIdentity<SERVICES>>>, Self::Error> {
        Ok(Progress::Complete(Evidence {
            scope,
            value: runtime::ReleasedIdentity {
                owned_reservations_released: true,
                shared_owners_preserved: true,
                report: core::DependencyReport::empty(),
            },
        }))
    }
}
