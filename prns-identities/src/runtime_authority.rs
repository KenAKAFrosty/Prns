use crate::{Error, IdentityStore};
use prns_identities_core::{Action, AdmissionGuard, Coordinator, EffectTicket, IdentityGuard};
use prns_identities_runtime::{Authority, Fault};

/// The authority the runtime checks before each effect: the coordinator's own
/// checks plus a check that this store still owns the catalog on disk. Once
/// another coordinator opens the same store, this authority refuses even the
/// tickets it issued. An asynchronous driver must check it when an effect runs,
/// not only when the effect was submitted.
pub struct CatalogAuthority<
    'a,
    'buffers,
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
> {
    store: &'a IdentityStore<IDENTITIES, OPERATIONS, SERVICES>,
    coordinator: &'a Coordinator<'buffers, IDENTITIES, OPERATIONS, SERVICES>,
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    IdentityStore<IDENTITIES, OPERATIONS, SERVICES>
{
    pub fn runtime_authority<'a, 'buffers>(
        &'a self,
        coordinator: &'a Coordinator<'buffers, IDENTITIES, OPERATIONS, SERVICES>,
    ) -> CatalogAuthority<'a, 'buffers, IDENTITIES, OPERATIONS, SERVICES> {
        CatalogAuthority {
            store: self,
            coordinator,
        }
    }
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize> Authority
    for CatalogAuthority<'_, '_, IDENTITIES, OPERATIONS, SERVICES>
{
    fn validate_action<const ACTION_SERVICES: usize>(
        &self,
        action: &Action<ACTION_SERVICES>,
    ) -> Result<(), Fault> {
        self.store
            .validate_owner(self.coordinator)
            .map_err(map_error)?;
        Authority::validate_action(self.coordinator, action)
    }

    fn validate_effect(&self, ticket: EffectTicket) -> Result<(), Fault> {
        self.store
            .validate_effect(self.coordinator, ticket)
            .map_err(map_error)
    }

    fn validate_admission(&self, guard: AdmissionGuard) -> Result<(), Fault> {
        self.store
            .validate_owner(self.coordinator)
            .map_err(map_error)?;
        Authority::validate_admission(self.coordinator, guard)
    }

    fn validate_quiescence_commit(
        &self,
        ticket: EffectTicket,
        identity: IdentityGuard,
    ) -> Result<(), Fault> {
        self.store
            .validate_owner(self.coordinator)
            .map_err(map_error)?;
        Authority::validate_quiescence_commit(self.coordinator, ticket, identity)
    }
}

/// The runtime only needs to refuse the dispatch; the store's own API keeps
/// the detailed error.
fn map_error(error: Error) -> Fault {
    match error {
        Error::Authority(fault) => Fault::Authority(fault),
        Error::Io(_)
        | Error::Codec(_)
        | Error::Entropy(_)
        | Error::Busy
        | Error::Bounds
        | Error::Corrupt
        | Error::Invariant
        | Error::MissingCatalog
        | Error::MissingKey
        | Error::KeyMismatch
        | Error::KeySourceMismatch
        | Error::WrongAction
        | Error::UnsafePath
        | Error::UnsafePermissions
        | Error::UnsafeOwner
        | Error::UnsupportedPlatform
        | Error::RevisionMismatch { .. }
        | Error::ForeignCatalog => Fault::AuthorityUnavailable,
    }
}
