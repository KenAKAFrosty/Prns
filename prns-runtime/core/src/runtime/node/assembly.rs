use core::marker::PhantomData;
use core::mem::MaybeUninit;

use crate::engine::RatchetPolicy;
use crate::engine::{EngineState, RemoteControlServiceConfiguration};
use crate::identity::held::HoldIdentityError;
use crate::identity::{Zeroizing, IDENTITY_SECRET_KEY_LEN};
use crate::remote_control::{
    FixedRemoteControlControllerGrantTable, FixedRemoteControlTargetAccessTable,
    RemoteControlControllerGrantTable, RemoteControlEndpoint, RemoteControlNodeIdentities,
    RemoteControlPairingAvailabilityDestination, RemoteControlRequestSet,
    RemoteControlSelfAnnouncement, RemoteControlService, RemoteControlTargetAccessTable,
    RevokeRemoteControlControllerOutcome, SetRemoteControlControllerGrantError,
    SetRemoteControlControllerGrantOutcome, DEFAULT_MAX_REMOTE_CONTROL_CONTROLLER_GRANTS,
    DEFAULT_MAX_REMOTE_CONTROL_TARGET_ACCESSES,
};
use crate::routing::links::resources::ResourceStrategy;
use crate::routing::request_handlers::{RequestHandlerError, RequestPathHash};
use crate::routing::upstream_app_destinations::RegisterDestinationError;
use crate::routing::{LinkRequestPolicy, ProofStrategy};
use crate::storage::StorageLayout;
use crate::storage::TablePushError;
use crate::units::ByteLimit;
use crate::wire::DestinationHash;

use super::super::remote_control::REMOTE_CONTROL_REQUEST_PLAINTEXT_MAX;
use super::super::request_endpoints::RequestEndpointSet;
use super::super::{
    ForgetRemoteControlTargetServiceError, PrnsEvent, RemoteControlAuthorizationRestoreError,
    RemoteControlAuthorizationRestoreOutcome, RemoteControlTargetInventory,
    RemoteControlTargetInventoryServiceError, ResolveRemoteControlTargetServiceError,
    ResolvedRemoteControlTarget, RevokeRemoteControlControllerServiceError,
    SetRemoteControlControllerGrantServiceError, SetRemoteControlTargetAccessServiceError,
};
use super::recipe::{PreConfiguredDestination, PrnsNodeRecipe, ServeMyRequestEndpoints};

pub struct AssembledNode<
    St,
    R,
    F,
    S,
    Controls = super::super::remote_control::NoRemoteControlHostControls,
> where
    S: StorageLayout,
{
    pub engine: EngineState<S>,
    pub remote_control: AssembledRemoteControl,
    pub controls: Controls,
    pub state: St,
    pub on_event: F,
    pub request_endpoints: PhantomData<R>,
}

#[derive(Debug)]
pub struct AssembledRemoteControl {
    available: Option<AvailableRemoteControl>,
}

#[derive(Debug)]
struct AvailableRemoteControl {
    identities: RemoteControlNodeIdentities,
    target_endpoint: RemoteControlEndpoint,
    request_endpoint_id: RequestPathHash,
    controller_grants:
        FixedRemoteControlControllerGrantTable<DEFAULT_MAX_REMOTE_CONTROL_CONTROLLER_GRANTS>,
    target_accesses:
        FixedRemoteControlTargetAccessTable<DEFAULT_MAX_REMOTE_CONTROL_TARGET_ACCESSES>,
    available_requests: RemoteControlRequestSet,
    self_announcement: RemoteControlSelfAnnouncement,
    pairing_availability_destination: RemoteControlPairingAvailabilityDestination,
}

impl AssembledRemoteControl {
    /// Disable authorization after an inconsistent committed activation. Recovery requires
    /// constructing a fresh service and restoring its durable authorization snapshots.
    pub fn require_authorization_recovery(&mut self) {
        self.available = None;
    }

    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.available.is_some()
    }

    #[must_use]
    pub const fn identities(&self) -> Option<&RemoteControlNodeIdentities> {
        match &self.available {
            Some(available) => Some(&available.identities),
            None => None,
        }
    }

    #[must_use]
    pub const fn target_endpoint(&self) -> Option<RemoteControlEndpoint> {
        match &self.available {
            Some(available) => Some(available.target_endpoint),
            None => None,
        }
    }

    #[must_use]
    pub const fn request_endpoint_id(&self) -> Option<RequestPathHash> {
        match &self.available {
            Some(available) => Some(available.request_endpoint_id),
            None => None,
        }
    }

    #[must_use]
    pub const fn controller_grants(
        &self,
    ) -> Option<&FixedRemoteControlControllerGrantTable<DEFAULT_MAX_REMOTE_CONTROL_CONTROLLER_GRANTS>>
    {
        match &self.available {
            Some(available) => Some(&available.controller_grants),
            None => None,
        }
    }

    #[must_use]
    pub const fn target_accesses(
        &self,
    ) -> Option<&FixedRemoteControlTargetAccessTable<DEFAULT_MAX_REMOTE_CONTROL_TARGET_ACCESSES>>
    {
        match &self.available {
            Some(available) => Some(&available.target_accesses),
            None => None,
        }
    }

    #[must_use]
    pub const fn available_requests(&self) -> RemoteControlRequestSet {
        match &self.available {
            Some(available) => available.available_requests,
            None => RemoteControlRequestSet::empty(),
        }
    }

    #[must_use]
    pub const fn self_announcement(&self) -> Option<RemoteControlSelfAnnouncement> {
        match &self.available {
            Some(available) => Some(available.self_announcement),
            None => None,
        }
    }

    #[must_use]
    pub const fn pairing_availability_destination(
        &self,
    ) -> Option<RemoteControlPairingAvailabilityDestination> {
        match &self.available {
            Some(available) => Some(available.pairing_availability_destination),
            None => None,
        }
    }

    #[must_use]
    pub fn request_configuration(
        &self,
        destination: DestinationHash,
        path: RequestPathHash,
    ) -> Option<(
        &FixedRemoteControlControllerGrantTable<DEFAULT_MAX_REMOTE_CONTROL_CONTROLLER_GRANTS>,
        RemoteControlRequestSet,
        RemoteControlSelfAnnouncement,
    )> {
        let available = self.available.as_ref()?;
        if destination != available.target_endpoint.destination_hash()
            || path != available.request_endpoint_id
        {
            return None;
        }
        Some((
            &available.controller_grants,
            available.available_requests,
            available.self_announcement,
        ))
    }

    #[must_use]
    pub fn request_configuration_mut(
        &mut self,
        destination: DestinationHash,
        path: RequestPathHash,
    ) -> Option<(
        &mut FixedRemoteControlControllerGrantTable<DEFAULT_MAX_REMOTE_CONTROL_CONTROLLER_GRANTS>,
        RemoteControlRequestSet,
        RemoteControlSelfAnnouncement,
    )> {
        let available = self.available.as_mut()?;
        if destination != available.target_endpoint.destination_hash()
            || path != available.request_endpoint_id
        {
            return None;
        }
        Some((
            &mut available.controller_grants,
            available.available_requests,
            available.self_announcement,
        ))
    }

    pub fn set_controller_grant(
        &mut self,
        grant: crate::remote_control::RemoteControlControllerGrant,
    ) -> Result<SetRemoteControlControllerGrantOutcome, SetRemoteControlControllerGrantServiceError>
    {
        self.available
            .as_mut()
            .ok_or(SetRemoteControlControllerGrantServiceError::Unavailable)?
            .controller_grants
            .set_controller_grant(grant)
            .map_err(Into::into)
    }

    pub fn revoke_controller(
        &mut self,
        controller: &crate::remote_control::RemoteControlControllerIdentity,
    ) -> Result<RevokeRemoteControlControllerOutcome, RevokeRemoteControlControllerServiceError>
    {
        Ok(self
            .available
            .as_mut()
            .ok_or(RevokeRemoteControlControllerServiceError::Unavailable)?
            .controller_grants
            .revoke_controller(controller))
    }

    pub fn set_target_access(
        &mut self,
        access: crate::remote_control::RemoteControlTargetAccess,
    ) -> Result<
        crate::remote_control::SetRemoteControlTargetAccessOutcome,
        SetRemoteControlTargetAccessServiceError,
    > {
        self.available
            .as_mut()
            .ok_or(SetRemoteControlTargetAccessServiceError::Unavailable)?
            .target_accesses
            .set_target_access(access)
            .map_err(Into::into)
    }

    pub fn resolve_target(
        &self,
        target: &crate::identity::IdentityHash,
    ) -> Result<ResolvedRemoteControlTarget, ResolveRemoteControlTargetServiceError> {
        let available = self
            .available
            .as_ref()
            .ok_or(ResolveRemoteControlTargetServiceError::Unavailable)?;
        let access = available
            .target_accesses
            .access_for(target)
            .ok_or(ResolveRemoteControlTargetServiceError::TargetNotAuthorized)?;
        Ok(ResolvedRemoteControlTarget::from((
            available.identities.controller(),
            access,
        )))
    }

    pub fn target_inventory(
        &self,
    ) -> Result<RemoteControlTargetInventory, RemoteControlTargetInventoryServiceError> {
        let available = self
            .available
            .as_ref()
            .ok_or(RemoteControlTargetInventoryServiceError::Unavailable)?;
        RemoteControlTargetInventory::try_from(&available.target_accesses).map_err(Into::into)
    }

    pub fn forget_target(
        &mut self,
        target: &crate::remote_control::RemoteControlTargetIdentity,
    ) -> Result<
        crate::remote_control::ForgetRemoteControlTargetOutcome,
        ForgetRemoteControlTargetServiceError,
    > {
        self.forget_target_by_hash(target.identity_hash())
    }

    pub fn forget_target_by_hash(
        &mut self,
        target: crate::identity::IdentityHash,
    ) -> Result<
        crate::remote_control::ForgetRemoteControlTargetOutcome,
        ForgetRemoteControlTargetServiceError,
    > {
        Ok(self
            .available
            .as_mut()
            .ok_or(ForgetRemoteControlTargetServiceError::Unavailable)?
            .target_accesses
            .forget_by_identity_hash(&target))
    }

    pub fn restore_controller_grants(
        &mut self,
        grants: impl IntoIterator<Item = crate::remote_control::RemoteControlControllerGrant>,
    ) -> Result<RemoteControlAuthorizationRestoreOutcome, RemoteControlAuthorizationRestoreError>
    {
        let available = self
            .available
            .as_mut()
            .ok_or(RemoteControlAuthorizationRestoreError::Unavailable)?;
        let mut restored = FixedRemoteControlControllerGrantTable::default();
        for grant in grants {
            restored.set_controller_grant(grant).map_err(
                |SetRemoteControlControllerGrantError::CapacityExhausted| {
                    RemoteControlAuthorizationRestoreError::CapacityExhausted
                },
            )?;
        }
        let restored_count = restored.len();
        available.controller_grants = restored;
        Ok(RemoteControlAuthorizationRestoreOutcome { restored_count })
    }

    pub fn restore_target_accesses(
        &mut self,
        accesses: impl IntoIterator<Item = crate::remote_control::RemoteControlTargetAccess>,
    ) -> Result<RemoteControlAuthorizationRestoreOutcome, RemoteControlAuthorizationRestoreError>
    {
        let available = self
            .available
            .as_mut()
            .ok_or(RemoteControlAuthorizationRestoreError::Unavailable)?;
        let mut restored = FixedRemoteControlTargetAccessTable::default();
        for access in accesses {
            restored.set_target_access(access).map_err(
                |crate::remote_control::SetRemoteControlTargetAccessError::CapacityExhausted| {
                    RemoteControlAuthorizationRestoreError::CapacityExhausted
                },
            )?;
        }
        let restored_count = restored.len();
        available.target_accesses = restored;
        Ok(RemoteControlAuthorizationRestoreOutcome { restored_count })
    }

    pub fn write_controller_grants_snapshot(
        &self,
        out: &mut [u8],
    ) -> Result<Option<usize>, crate::persistence::SnapshotSealError> {
        let Some(available) = &self.available else {
            return Ok(None);
        };
        crate::persistence::write_remote_control_controller_grants_snapshot(
            &available.controller_grants,
            out,
        )
        .map(Some)
    }

    pub fn write_target_accesses_snapshot(
        &self,
        out: &mut [u8],
    ) -> Result<Option<usize>, crate::persistence::SnapshotSealError> {
        let Some(available) = &self.available else {
            return Ok(None);
        };
        crate::persistence::write_remote_control_target_accesses_snapshot(
            &available.target_accesses,
            out,
        )
        .map(Some)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigureRemoteControlServiceError {
    BuildControllerGrants(SetRemoteControlControllerGrantError),
    ConfigureService(crate::engine::ConfigureRemoteControlServiceError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigurePreconfiguredDestinationError {
    HoldIdentity(HoldIdentityError),
    Register(RegisterDestinationError),
    RegisterRequestHandler(TablePushError),
    SeedRequester(RequestHandlerError),
    ServesEmptyEndpointSet,
    RequestEndpointNotInSet(&'static str),
}

struct SingleDestinationConfiguration<'a> {
    app_name: &'a str,
    aspects: &'a [&'a str],
    identity: Zeroizing<[u8; IDENTITY_SECRET_KEY_LEN]>,
    app_data: &'a [u8],
    proof: ProofStrategy,
    link_requests: LinkRequestPolicy,
    ratchet: RatchetPolicy,
    resource_strategy: ResourceStrategy,
    maximum_request_bytes: ByteLimit,
}

pub fn configure_preconfigured_destination<'a, St, R, S>(
    engine: &mut EngineState<S>,
    destination: PreConfiguredDestination<'a>,
) -> Result<DestinationHash, ConfigurePreconfiguredDestinationError>
where
    R: RequestEndpointSet<St>,
    S: StorageLayout,
{
    match destination {
        PreConfiguredDestination::Plain { app_name, aspects } => engine
            .register_plain_destination(app_name, aspects)
            .map_err(ConfigurePreconfiguredDestinationError::Register),
        PreConfiguredDestination::Group {
            app_name,
            aspects,
            identity,
            shared_key,
        } => engine
            .register_group_destination(&identity, app_name, aspects, shared_key)
            .map_err(ConfigurePreconfiguredDestinationError::Register),
        PreConfiguredDestination::Single {
            app_name,
            aspects,
            identity,
            announce_app_data,
            proof,
            link_requests,
            ratchet,
            resource_strategy,
            maximum_request_bytes,
            request_endpoints,
        } => configure_single_destination::<St, R, S>(
            engine,
            SingleDestinationConfiguration {
                app_name,
                aspects,
                identity,
                app_data: announce_app_data,
                proof,
                link_requests,
                ratchet,
                resource_strategy,
                maximum_request_bytes,
            },
            request_endpoints,
        ),
    }
}

pub fn configure_remote_control_service<S>(
    engine: &mut EngineState<S>,
    service: RemoteControlService<'_>,
) -> Result<AssembledRemoteControl, ConfigureRemoteControlServiceError>
where
    S: StorageLayout,
{
    let Some(configuration) = service.into_configuration() else {
        return Ok(AssembledRemoteControl { available: None });
    };
    let available_requests = configuration.available_requests();
    let (identity_secrets, initial_controller_grants, self_announcement) =
        configuration.into_parts();
    let mut controller_grants = FixedRemoteControlControllerGrantTable::default();
    for grant in initial_controller_grants.grants() {
        controller_grants
            .set_controller_grant(*grant)
            .map_err(ConfigureRemoteControlServiceError::BuildControllerGrants)?;
    }
    let configured_service = engine
        .configure_remote_control_service(RemoteControlServiceConfiguration {
            identity_secrets,
            maximum_request_bytes: ByteLimit::Maximum(REMOTE_CONTROL_REQUEST_PLAINTEXT_MAX as u64),
        })
        .map_err(ConfigureRemoteControlServiceError::ConfigureService)?;
    let (identities, target_endpoint, request_endpoint_id, pairing_availability_destination) =
        configured_service.into_parts();
    Ok(AssembledRemoteControl {
        available: Some(AvailableRemoteControl {
            identities,
            target_endpoint,
            request_endpoint_id,
            controller_grants,
            target_accesses: FixedRemoteControlTargetAccessTable::default(),
            available_requests,
            self_announcement,
            pairing_availability_destination,
        }),
    })
}

fn configure_single_destination<St, R, S>(
    engine: &mut EngineState<S>,
    configuration: SingleDestinationConfiguration<'_>,
    request_endpoints: ServeMyRequestEndpoints,
) -> Result<DestinationHash, ConfigurePreconfiguredDestinationError>
where
    R: RequestEndpointSet<St>,
    S: StorageLayout,
{
    validate_request_endpoint_selection::<St, R>(request_endpoints)?;
    let SingleDestinationConfiguration {
        app_name,
        aspects,
        identity,
        app_data,
        proof,
        link_requests,
        ratchet,
        resource_strategy,
        maximum_request_bytes,
    } = configuration;
    let held = engine
        .hold_identity(identity)
        .map_err(ConfigurePreconfiguredDestinationError::HoldIdentity)?;
    let destination = engine
        .register_single_destination(
            &held,
            app_name,
            aspects,
            app_data,
            proof,
            link_requests,
            ratchet,
        )
        .map_err(ConfigurePreconfiguredDestinationError::Register)?;
    engine.set_default_resource_strategy(&destination, resource_strategy);
    engine.set_maximum_request_bytes(&destination, maximum_request_bytes);
    if request_endpoints.serves_any() {
        register_request_routes_for::<St, R, S>(engine, destination, request_endpoints)?;
    }
    Ok(destination)
}

fn validate_request_endpoint_selection<St, R>(
    selection: ServeMyRequestEndpoints,
) -> Result<(), ConfigurePreconfiguredDestinationError>
where
    R: RequestEndpointSet<St>,
{
    match selection {
        ServeMyRequestEndpoints::No => Ok(()),
        ServeMyRequestEndpoints::Yes => {
            if R::REGISTRATIONS.is_empty() {
                Err(ConfigurePreconfiguredDestinationError::ServesEmptyEndpointSet)
            } else {
                Ok(())
            }
        }
        ServeMyRequestEndpoints::Selected(selected) => {
            if selected.is_empty() {
                return Err(ConfigurePreconfiguredDestinationError::ServesEmptyEndpointSet);
            }
            for path in selected {
                if !R::REGISTRATIONS
                    .iter()
                    .any(|(registered, _)| registered == path)
                {
                    return Err(
                        ConfigurePreconfiguredDestinationError::RequestEndpointNotInSet(path),
                    );
                }
            }
            Ok(())
        }
    }
}

fn register_request_routes_for<St, R, S>(
    engine: &mut EngineState<S>,
    destination: DestinationHash,
    selection: ServeMyRequestEndpoints,
) -> Result<(), ConfigurePreconfiguredDestinationError>
where
    R: RequestEndpointSet<St>,
    S: StorageLayout,
{
    for (path, policy) in R::REGISTRATIONS {
        if !selection.includes(path) {
            continue;
        }
        engine
            .register_request_handler(&destination, path, policy.engine_policy())
            .map_err(ConfigurePreconfiguredDestinationError::RegisterRequestHandler)?;
        for seed in policy.seed_list() {
            engine
                .allow_requester(&destination, path, *seed)
                .map_err(ConfigurePreconfiguredDestinationError::SeedRequester)?;
        }
    }
    Ok(())
}

pub fn assemble_node<'a, D, St, R, F, I, S, P, C>(
    recipe: PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
) -> (AssembledNode<St, R, F, S, C>, I, P)
where
    D: IntoIterator<Item = PreConfiguredDestination<'a>>,
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
    S: StorageLayout,
    C: super::super::remote_control::RemoteControlHostControls,
{
    assemble_node_with_interface_watch(
        recipe,
        crate::remote_control::RemoteControlInterfaceWatchSupport::Unavailable,
    )
}

#[allow(clippy::expect_used)]
pub fn assemble_node_with_interface_watch<'a, D, St, R, F, I, S, P, C>(
    recipe: PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
    interface_watch: crate::remote_control::RemoteControlInterfaceWatchSupport,
) -> (AssembledNode<St, R, F, S, C>, I, P)
where
    D: IntoIterator<Item = PreConfiguredDestination<'a>>,
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
    S: StorageLayout,
    C: super::super::remote_control::RemoteControlHostControls,
{
    let PrnsNodeRecipe {
        transport_identity,
        remote_control,
        pre_configured_destinations,
        app_state,
        storage: _,
        request_endpoints: _,
        interfaces,
        persistence,
        on_event,
    } = recipe;

    let (remote_control, controls) =
        remote_control.into_parts_with_interface_watch(interface_watch);
    let mut engine = EngineState::<S>::default();
    let remote_control = configure_remote_control_service(&mut engine, remote_control)
        .expect("the RemoteControl service fits the node storage");
    let mut node = AssembledNode {
        engine,
        remote_control,
        controls,
        state: app_state,
        on_event,
        request_endpoints: PhantomData,
    };
    configure_assembled_node(&mut node, pre_configured_destinations, transport_identity);
    (node, interfaces, persistence)
}

#[expect(
    unsafe_code,
    clippy::undocumented_unsafe_blocks,
    reason = "every AssembledNode field is initialized before the slot is exposed"
)]
#[allow(clippy::expect_used)]
pub fn assemble_node_in_place<'a, 'slot, D, St, R, F, I, S, P, C>(
    slot: &'slot mut MaybeUninit<AssembledNode<St, R, F, S, C>>,
    recipe: PrnsNodeRecipe<'a, D, St, R, F, I, S, P, C>,
) -> (&'slot mut AssembledNode<St, R, F, S, C>, I, P)
where
    D: IntoIterator<Item = PreConfiguredDestination<'a>>,
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
    S: StorageLayout,
    C: super::super::remote_control::RemoteControlHostControls,
{
    let PrnsNodeRecipe {
        transport_identity,
        remote_control,
        pre_configured_destinations,
        app_state,
        storage: _,
        request_endpoints: _,
        interfaces,
        persistence,
        on_event,
    } = recipe;
    let (remote_control, controls) = remote_control.into_parts();
    let node = slot.as_mut_ptr();
    unsafe {
        let engine =
            &mut *core::ptr::addr_of_mut!((*node).engine).cast::<MaybeUninit<EngineState<S>>>();
        EngineState::init_in_place(engine);
        let engine = &mut *core::ptr::addr_of_mut!((*node).engine);
        let remote_control = configure_remote_control_service(engine, remote_control)
            .expect("the RemoteControl service fits the node storage");
        core::ptr::addr_of_mut!((*node).remote_control).write(remote_control);
        core::ptr::addr_of_mut!((*node).controls).write(controls);
        core::ptr::addr_of_mut!((*node).state).write(app_state);
        core::ptr::addr_of_mut!((*node).on_event).write(on_event);
        core::ptr::addr_of_mut!((*node).request_endpoints).write(PhantomData);
    }
    let node = unsafe { slot.assume_init_mut() };
    configure_assembled_node(node, pre_configured_destinations, transport_identity);
    (node, interfaces, persistence)
}

#[allow(clippy::expect_used)]
fn configure_assembled_node<'a, D, St, R, F, S, C>(
    node: &mut AssembledNode<St, R, F, S, C>,
    pre_configured_destinations: D,
    transport_identity: Option<Zeroizing<[u8; IDENTITY_SECRET_KEY_LEN]>>,
) where
    D: IntoIterator<Item = PreConfiguredDestination<'a>>,
    R: RequestEndpointSet<St>,
    F: FnMut(PrnsEvent<'_>, &St),
    S: StorageLayout,
{
    let mut any_destination_declared = false;
    let mut any_destination_serves = false;
    for destination in pre_configured_destinations {
        any_destination_declared = true;
        any_destination_serves |= match &destination {
            PreConfiguredDestination::Single {
                request_endpoints, ..
            } => request_endpoints.serves_any(),
            PreConfiguredDestination::Plain { .. } | PreConfiguredDestination::Group { .. } => {
                false
            }
        };
        configure_preconfigured_destination::<St, R, S>(&mut node.engine, destination)
            .expect("recipe destination is valid and fits the store");
    }
    assert!(
        R::REGISTRATIONS.is_empty() || any_destination_serves || !any_destination_declared,
        "the recipe declares request endpoints but no destination serves them; set request_endpoints to Yes or Selected on a destination"
    );

    if let Some(secret) = transport_identity {
        let identity = node
            .engine
            .hold_identity(secret)
            .expect("the transport identity fits the held-identity store");
        node.engine
            .set_transport_identity(&identity)
            .expect("the transport identity was just held");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::routable_descriptor;
    use crate::engine::{
        CommandId, EgressTarget, EngineReaction, IssuedCommand, Journaled,
        OpenRemoteControlPairing, PrnsCommand, Settlement,
    };
    use crate::identity::vault::IdentitySecretKey;
    use crate::identity::IdentityHash;
    use crate::interfaces::{AttachedInterfaces, InterfaceId};
    use crate::remote_control::{
        RemoteControlControllerGrant, RemoteControlControllerGrants,
        RemoteControlControllerIdentity, RemoteControlControllerIdentitySecret,
        RemoteControlInitialControllerGrants, RemoteControlNodeIdentitySecrets,
        RemoteControlPairingAttemptTimeout, RemoteControlPairingExpiresAfter,
        RemoteControlPairingPermissions, RemoteControlPairingPublicAppDataBytes,
        RemoteControlPairingView, RemoteControlRequestKind, RemoteControlRequestSet,
        RemoteControlStorageRequirements, RemoteControlTargetAccess,
        RemoteControlTargetAccessTable, RemoteControlTargetIdentity,
        RemoteControlTargetIdentitySecret, REMOTE_CONTROL_NODE_IDENTITY_COUNT,
    };
    use crate::routing::request_handlers::RequestPathHash;
    use crate::runtime::request_endpoints::{Decline, RequestContext, RequestEndpointPolicy};
    use crate::runtime::{ManuallyAttached, NoPersistence};
    use crate::storage::{StorageCapacity, StorageLayout, TestFixedStorage};
    use crate::units::{DurationMillis, InstantMillis};

    type Storage = TestFixedStorage<4, 4, 128, 4, 4, 4, 2, 2, 2, 2, 2, 2>;
    type RemoteControlOnlyStorage = TestFixedStorage<
        4,
        4,
        128,
        { RemoteControlStorageRequirements::AVAILABLE.upstream_app_destinations() },
        { RemoteControlStorageRequirements::AVAILABLE.held_identities() },
        4,
        2,
        2,
        2,
        2,
        2,
        2,
        { RemoteControlStorageRequirements::AVAILABLE.request_handlers() },
    >;

    struct Routes;

    fn remote_control_identity_secrets(
        controller_fill: u8,
        target_fill: u8,
    ) -> RemoteControlNodeIdentitySecrets {
        RemoteControlNodeIdentitySecrets::new(
            RemoteControlControllerIdentitySecret::from(IdentitySecretKey::new(
                [controller_fill; IDENTITY_SECRET_KEY_LEN],
            )),
            RemoteControlTargetIdentitySecret::from(IdentitySecretKey::new(
                [target_fill; IDENTITY_SECRET_KEY_LEN],
            )),
        )
        .unwrap()
    }

    #[test]
    fn watch_capability_requires_the_runtime_producer() {
        let setup = || {
            super::super::super::RemoteControlNodeSetup::new(
                RemoteControlService::with_capabilities(
                    remote_control_identity_secrets(0x31, 0x32),
                    RemoteControlInitialControllerGrants::Nobody,
                    RemoteControlSelfAnnouncement::Unavailable,
                    crate::remote_control::RemoteControlCapabilities::describe_only()
                        .with_request(RemoteControlRequestKind::WatchInterfaces),
                ),
            )
        };
        let (portable_service, _) = setup().into_parts();
        assert!(!portable_service
            .available_requests()
            .supports(RemoteControlRequestKind::WatchInterfaces));
        let (tokio_service, _) = setup().into_parts_with_interface_watch(
            crate::remote_control::RemoteControlInterfaceWatchSupport::RuntimeSnapshots,
        );
        assert!(tokio_service
            .available_requests()
            .supports(RemoteControlRequestKind::WatchInterfaces));
    }

    fn remote_control_controller(fill: u8) -> RemoteControlControllerIdentity {
        *remote_control_identity_secrets(fill, fill.saturating_add(1))
            .identities()
            .controller()
    }

    fn remote_control_grant(fill: u8) -> RemoteControlControllerGrant {
        RemoteControlControllerGrant::new(
            remote_control_controller(fill),
            crate::remote_control::RemoteControlControllerAuthority::Operator,
            RemoteControlRequestSet::only(RemoteControlRequestKind::Describe),
        )
        .unwrap()
    }

    fn remote_control_target(fill: u8) -> RemoteControlTargetIdentity {
        let identities = remote_control_identity_secrets(fill, fill.saturating_add(1)).identities();
        RemoteControlTargetIdentity::new(*identities.target().public_keys())
    }

    fn remote_control_target_access(fill: u8) -> RemoteControlTargetAccess {
        RemoteControlTargetAccess::new(
            remote_control_target(fill),
            crate::remote_control::RemoteControlControllerAuthority::Operator,
            RemoteControlRequestSet::only(RemoteControlRequestKind::Describe),
        )
        .unwrap()
    }

    fn remote_control_service() -> RemoteControlService<'static> {
        RemoteControlService::new(
            remote_control_identity_secrets(0x71, 0x72),
            RemoteControlInitialControllerGrants::Nobody,
            RemoteControlSelfAnnouncement::Unavailable,
        )
    }

    impl RequestEndpointSet<()> for Routes {
        const REGISTRATIONS: &'static [(&'static str, RequestEndpointPolicy)] = &[
            ("/test", RequestEndpointPolicy::AllowList(&[])),
            ("/other", RequestEndpointPolicy::AllowList(&[])),
        ];

        async fn dispatch(
            _cx: RequestContext<'_, ()>,
            _node: &impl crate::runtime::PrnsNodeApi,
            _path_hash: RequestPathHash,
        ) -> Result<(), Decline> {
            Err(Decline::Ignore)
        }
    }

    impl RequestEndpointSet<crate::runtime::NoRemoteControlHostControls> for Routes {
        const REGISTRATIONS: &'static [(&'static str, RequestEndpointPolicy)] = &[
            ("/test", RequestEndpointPolicy::AllowList(&[])),
            ("/other", RequestEndpointPolicy::AllowList(&[])),
        ];

        async fn dispatch(
            _cx: RequestContext<'_, crate::runtime::NoRemoteControlHostControls>,
            _node: &impl crate::runtime::PrnsNodeApi,
            _path_hash: RequestPathHash,
        ) -> Result<(), Decline> {
            Err(Decline::Ignore)
        }
    }

    fn configured_engine(
        request_endpoints: ServeMyRequestEndpoints,
        maximum_request_bytes: ByteLimit,
    ) -> (EngineState<Storage>, DestinationHash) {
        let mut engine = EngineState::<Storage>::default();
        let destination = configure_preconfigured_destination::<(), Routes, Storage>(
            &mut engine,
            PreConfiguredDestination::Single {
                app_name: "test",
                aspects: &["requests"],
                identity: Zeroizing::new([0x11; IDENTITY_SECRET_KEY_LEN]),
                announce_app_data: &[],
                proof: ProofStrategy::ProveAll,
                link_requests: LinkRequestPolicy::AcceptAll,
                ratchet: RatchetPolicy::NoRatchets,
                resource_strategy: ResourceStrategy::AcceptNone,
                maximum_request_bytes,
                request_endpoints,
            },
        )
        .expect("the test destination fits fixed storage");
        (engine, destination)
    }

    #[test]
    fn node_route_set_attaches_routes_to_the_destination() {
        let (mut engine, destination) =
            configured_engine(ServeMyRequestEndpoints::Yes, ByteLimit::Unlimited);

        assert_eq!(
            engine.allow_requester(&destination, "/test", IdentityHash::new([0x22; 16])),
            Ok(())
        );
    }

    #[test]
    fn none_leaves_routes_unattached_from_the_destination() {
        let (mut engine, destination) =
            configured_engine(ServeMyRequestEndpoints::No, ByteLimit::Unlimited);

        assert_eq!(
            engine.allow_requester(&destination, "/test", IdentityHash::new([0x22; 16])),
            Err(RequestHandlerError::NoSuchHandler)
        );
    }

    #[test]
    fn selected_attaches_only_named_routes_to_the_destination() {
        let (mut engine, destination) = configured_engine(
            ServeMyRequestEndpoints::Selected(&["/test"]),
            ByteLimit::Unlimited,
        );
        let requester = IdentityHash::new([0x22; 16]);

        assert_eq!(
            engine.allow_requester(&destination, "/test", requester),
            Ok(())
        );
        assert_eq!(
            engine.allow_requester(&destination, "/other", requester),
            Err(RequestHandlerError::NoSuchHandler)
        );
    }

    #[test]
    fn selected_rejects_a_path_outside_the_endpoint_set_before_registration() {
        let mut engine = EngineState::<Storage>::default();
        let result = configure_preconfigured_destination::<(), Routes, Storage>(
            &mut engine,
            PreConfiguredDestination::Single {
                app_name: "test",
                aspects: &["requests"],
                identity: Zeroizing::new([0x11; IDENTITY_SECRET_KEY_LEN]),
                announce_app_data: &[],
                proof: ProofStrategy::ProveAll,
                link_requests: LinkRequestPolicy::AcceptAll,
                ratchet: RatchetPolicy::NoRatchets,
                resource_strategy: ResourceStrategy::AcceptNone,
                maximum_request_bytes: ByteLimit::Unlimited,
                request_endpoints: ServeMyRequestEndpoints::Selected(&["/missing"]),
            },
        );

        assert_eq!(
            result,
            Err(ConfigurePreconfiguredDestinationError::RequestEndpointNotInSet("/missing"))
        );
        assert_eq!(engine.upstream_app_destinations().count(), 0);
    }

    #[test]
    fn recipe_request_limit_reaches_the_registered_destination() {
        let (engine, destination) =
            configured_engine(ServeMyRequestEndpoints::No, ByteLimit::Maximum(1_024));

        assert_eq!(
            engine
                .upstream_app_destinations()
                .find(|registered| registered.destination == destination)
                .and_then(|registered| match registered.kind {
                    crate::routing::upstream_app_destinations::UpstreamAppDestinationKind::Single {
                        maximum_request_bytes,
                        ..
                    } => Some(maximum_request_bytes),
                    crate::routing::upstream_app_destinations::UpstreamAppDestinationKind::Plain
                    | crate::routing::upstream_app_destinations::UpstreamAppDestinationKind::Group => None,
                }),
            Some(ByteLimit::Maximum(1_024)),
        );
    }

    #[test]
    fn authorization_recovery_disables_service_without_emitting_empty_snapshots() {
        let mut engine = EngineState::<Storage>::default();
        let mut remote =
            configure_remote_control_service(&mut engine, remote_control_service()).unwrap();
        let destination = remote.target_endpoint().unwrap().destination_hash();
        let path = remote.request_endpoint_id().unwrap();
        let grant = remote_control_grant(0x41);
        let access = || remote_control_target_access(0x43);
        remote.set_controller_grant(grant).unwrap();
        remote.set_target_access(access()).unwrap();
        for _ in 0..2 {
            remote.require_authorization_recovery();
            assert!(!remote.is_available());
            assert!(remote.identities().is_none());
            assert!(remote.target_endpoint().is_none());
            assert!(remote.request_endpoint_id().is_none());
            assert!(remote.self_announcement().is_none());
            assert!(remote.pairing_availability_destination().is_none());
            assert!(remote.controller_grants().is_none());
            assert!(remote.target_accesses().is_none());
            assert_eq!(
                remote.available_requests(),
                RemoteControlRequestSet::empty()
            );
            assert!(remote.request_configuration(destination, path).is_none());
            assert!(remote
                .request_configuration_mut(destination, path)
                .is_none());
            assert_eq!(remote.write_controller_grants_snapshot(&mut []), Ok(None));
            assert_eq!(remote.write_target_accesses_snapshot(&mut []), Ok(None));
            assert_eq!(
                remote.set_controller_grant(grant),
                Err(SetRemoteControlControllerGrantServiceError::Unavailable)
            );
            assert_eq!(
                remote.revoke_controller(grant.controller()),
                Err(RevokeRemoteControlControllerServiceError::Unavailable)
            );
            assert_eq!(
                remote.set_target_access(access()),
                Err(SetRemoteControlTargetAccessServiceError::Unavailable)
            );
            assert_eq!(
                remote.restore_controller_grants([grant]),
                Err(RemoteControlAuthorizationRestoreError::Unavailable)
            );
            assert_eq!(
                remote.restore_target_accesses([access()]),
                Err(RemoteControlAuthorizationRestoreError::Unavailable)
            );
        }
    }

    #[test]
    fn remote_control_service_registers_its_independent_target_and_controller_grants() {
        let mut engine = EngineState::<Storage>::default();
        let identity_secrets = remote_control_identity_secrets(0x31, 0x32);
        let expected_identities = identity_secrets.identities();
        let grants = [remote_control_grant(0x41), remote_control_grant(0x51)];
        let mut expected_grants = grants;
        expected_grants.sort_by(|left, right| {
            left.controller()
                .identity_hash()
                .as_bytes()
                .cmp(right.controller().identity_hash().as_bytes())
        });
        let initial_controller_grants = RemoteControlInitialControllerGrants::Grants(
            RemoteControlControllerGrants::try_from(grants.as_slice()).unwrap(),
        );
        let service = RemoteControlService::new(
            identity_secrets,
            initial_controller_grants,
            RemoteControlSelfAnnouncement::Destination(DestinationHash::new([0x61; 16])),
        );

        let configured = configure_remote_control_service(&mut engine, service).unwrap();
        let target_endpoint = configured.target_endpoint().unwrap();
        let target_destination = target_endpoint.destination_hash();
        let pairing_availability_destination =
            RemoteControlPairingAvailabilityDestination::canonical();

        assert_eq!(configured.identities(), Some(&expected_identities));
        assert_eq!(
            configured
                .controller_grants()
                .unwrap()
                .grants_in_identity_hash_order(),
            expected_grants.as_slice()
        );
        assert!(configured.target_accesses().unwrap().is_empty());
        assert_eq!(
            configured.pairing_availability_destination(),
            Some(pairing_availability_destination),
        );
        assert_eq!(
            engine.remote_control_pairing_view(),
            crate::remote_control::RemoteControlPairingView::Closed,
        );
        assert_eq!(engine.transport_id(), None);
        assert_eq!(engine.held_identity_hashes().len(), 2);
        assert_eq!(engine.upstream_app_destinations().count(), 2);
        assert_eq!(
            engine
                .upstream_app_destinations()
                .find(|registered| registered.destination == target_destination)
                .map(|registered| registered.kind),
            Some(
                crate::routing::upstream_app_destinations::UpstreamAppDestinationKind::Single {
                    registration_generation: 1,
                    ingress: crate::routing::upstream_app_destinations::SingleIngress::Accepting,
                    identity: expected_identities.target().identity_hash(),
                    proof_strategy: ProofStrategy::ProveAll,
                    link_request_policy: LinkRequestPolicy::AcceptAll,
                    resource_strategy: ResourceStrategy::AcceptNone,
                    maximum_request_bytes: ByteLimit::Maximum(
                        REMOTE_CONTROL_REQUEST_PLAINTEXT_MAX as u64,
                    ),
                    ratchet_policy: RatchetPolicy::NoRatchets,
                },
            ),
        );
        assert_eq!(
            engine
                .upstream_app_destinations()
                .find(|registered| {
                    registered.destination == pairing_availability_destination.destination_hash()
                })
                .map(|registered| registered.kind),
            Some(crate::routing::upstream_app_destinations::UpstreamAppDestinationKind::Plain),
        );
    }

    #[test]
    fn target_access_restoration_is_atomic() {
        let mut engine = EngineState::<Storage>::default();
        let mut configured =
            configure_remote_control_service(&mut engine, remote_control_service()).unwrap();

        let restored = configured
            .restore_target_accesses([
                remote_control_target_access(0x21),
                remote_control_target_access(0x31),
            ])
            .unwrap();
        assert_eq!(restored.restored_count, 2);
        assert_eq!(configured.target_accesses().unwrap().len(), 2);

        let overflowing = (0u8..9)
            .map(|offset| remote_control_target_access(0x41u8.saturating_add(offset)))
            .collect::<std::vec::Vec<_>>();
        assert_eq!(
            configured.restore_target_accesses(overflowing),
            Err(RemoteControlAuthorizationRestoreError::CapacityExhausted),
        );
        assert_eq!(configured.target_accesses().unwrap().len(), 2);
    }

    #[test]
    fn target_resolution_projects_only_authoritative_operational_facts() {
        let mut engine = EngineState::<Storage>::default();
        let mut remote_control =
            configure_remote_control_service(&mut engine, remote_control_service()).unwrap();
        let access = remote_control_target_access(0x21);
        let target = access.target().identity_hash();
        let expected = ResolvedRemoteControlTarget::from((
            remote_control.identities().unwrap().controller(),
            &access,
        ));
        assert_eq!(expected.target(), target);

        assert_eq!(
            remote_control.resolve_target(&target),
            Err(ResolveRemoteControlTargetServiceError::TargetNotAuthorized),
        );
        assert_eq!(
            remote_control.set_target_access(access),
            Ok(crate::remote_control::SetRemoteControlTargetAccessOutcome::Added),
        );
        assert_eq!(remote_control.resolve_target(&target), Ok(expected));

        let unavailable =
            configure_remote_control_service(&mut engine, RemoteControlService::Unavailable)
                .unwrap();
        assert_eq!(
            unavailable.resolve_target(&target),
            Err(ResolveRemoteControlTargetServiceError::Unavailable),
        );
    }

    #[test]
    fn target_inventory_is_an_ordered_projection_of_authorized_targets() {
        let mut engine = EngineState::<Storage>::default();
        let mut remote_control =
            configure_remote_control_service(&mut engine, remote_control_service()).unwrap();
        assert!(remote_control.target_inventory().unwrap().is_empty());

        let first = remote_control_target_access(0x21);
        let second = RemoteControlTargetAccess::new(
            remote_control_target(0x31),
            crate::remote_control::RemoteControlControllerAuthority::Administrator,
            RemoteControlRequestSet::all(),
        )
        .unwrap();
        let first_projection = crate::runtime::AuthorizedRemoteControlTarget::from(&first);
        let second_projection = crate::runtime::AuthorizedRemoteControlTarget::from(&second);
        let expected = if first_projection.identity_hash().as_bytes()
            < second_projection.identity_hash().as_bytes()
        {
            [first_projection, second_projection]
        } else {
            [second_projection, first_projection]
        };

        assert_eq!(
            remote_control.set_target_access(second),
            Ok(crate::remote_control::SetRemoteControlTargetAccessOutcome::Added),
        );
        assert_eq!(
            remote_control.set_target_access(first),
            Ok(crate::remote_control::SetRemoteControlTargetAccessOutcome::Added),
        );
        assert_eq!(
            remote_control.target_inventory().unwrap().targets(),
            expected.as_slice(),
        );

        let unavailable =
            configure_remote_control_service(&mut engine, RemoteControlService::Unavailable)
                .unwrap();
        assert_eq!(
            unavailable.target_inventory(),
            Err(RemoteControlTargetInventoryServiceError::Unavailable),
        );
    }

    #[test]
    fn available_remote_control_and_open_pairing_fit_their_storage_requirements() {
        let requirements = &RemoteControlStorageRequirements::AVAILABLE;
        let mut engine = EngineState::<RemoteControlOnlyStorage>::default();
        let configured = configure_remote_control_service(&mut engine, remote_control_service())
            .expect("available RemoteControl fits its advertised storage requirements");

        assert!(configured.is_available());
        assert!(configured.request_endpoint_id().is_some());
        assert_eq!(
            (
                <RemoteControlOnlyStorage as StorageLayout>::LIMITS.held_identities,
                <RemoteControlOnlyStorage as StorageLayout>::LIMITS.upstream_app_destinations,
            ),
            (
                StorageCapacity::Fixed(requirements.held_identities()),
                StorageCapacity::Fixed(requirements.upstream_app_destinations()),
            ),
        );
        assert_eq!(requirements.request_handlers(), 2);

        let interfaces = [routable_descriptor(InterfaceId::new([0x91; 8]))];
        let mut pairing_result = None;
        let _ = engine.ingest_command_into(
            IssuedCommand {
                id: CommandId(1),
                command: PrnsCommand::OpenRemoteControlPairing(OpenRemoteControlPairing {
                    target: EgressTarget::AllInterfaces,
                    expires_after: RemoteControlPairingExpiresAfter::try_from(DurationMillis(
                        60_000,
                    ))
                    .unwrap(),
                    attempt_timeout: RemoteControlPairingAttemptTimeout::try_from(DurationMillis(
                        30_000,
                    ))
                    .unwrap(),
                    permissions: RemoteControlPairingPermissions::try_from(
                        RemoteControlRequestSet::only(RemoteControlRequestKind::Describe),
                    )
                    .unwrap(),
                    public_app_data: RemoteControlPairingPublicAppDataBytes::try_from(
                        b"fixed storage".as_slice(),
                    )
                    .unwrap(),
                }),
            },
            AttachedInterfaces::new(&interfaces),
            InstantMillis(1_000),
            &mut |bytes| bytes.fill(0xA1),
            &mut |reaction| {
                if let EngineReaction::Journaled(Journaled::CommandSettled {
                    settlement: Settlement::OpenRemoteControlPairing(result),
                    ..
                }) = reaction
                {
                    pairing_result = Some(result);
                }
            },
        );
        let opened = pairing_result
            .expect("open pairing command settles")
            .expect("open pairing fits the advertised storage requirements");

        assert_eq!(engine.held_identity_hashes().len(), 3);
        assert_eq!(engine.upstream_app_destinations().count(), 3);
        assert!(matches!(
            engine.remote_control_pairing_view(),
            RemoteControlPairingView::Open(session) if session.endpoint() == opened.endpoint
        ));
    }

    #[test]
    fn unavailable_remote_control_registers_nothing() {
        let mut engine = EngineState::<Storage>::default();
        let mut remote_control =
            configure_remote_control_service(&mut engine, RemoteControlService::Unavailable)
                .unwrap();
        let grant = remote_control_grant(0x41);

        assert!(!remote_control.is_available());
        assert_eq!(remote_control.identities(), None);
        assert_eq!(remote_control.target_endpoint(), None);
        assert_eq!(remote_control.request_endpoint_id(), None);
        assert_eq!(remote_control.pairing_availability_destination(), None);
        assert_eq!(
            engine.remote_control_pairing_view(),
            crate::remote_control::RemoteControlPairingView::Unavailable,
        );
        assert_eq!(
            remote_control.available_requests(),
            RemoteControlRequestSet::empty()
        );
        assert_eq!(engine.held_identity_hashes().len(), 0);
        assert_eq!(engine.upstream_app_destinations().count(), 0);
        assert_eq!(
            remote_control.set_controller_grant(grant),
            Err(SetRemoteControlControllerGrantServiceError::Unavailable),
        );
        assert_eq!(
            remote_control.revoke_controller(grant.controller()),
            Err(RevokeRemoteControlControllerServiceError::Unavailable),
        );
    }

    #[test]
    fn assembled_remote_control_owns_controller_grant_changes() {
        let mut engine = EngineState::<Storage>::default();
        let mut remote_control =
            configure_remote_control_service(&mut engine, remote_control_service()).unwrap();
        let initial = remote_control_grant(0x41);
        let updated = RemoteControlControllerGrant::new(
            *initial.controller(),
            crate::remote_control::RemoteControlControllerAuthority::Operator,
            RemoteControlRequestSet::only(RemoteControlRequestKind::AnnounceSelf),
        )
        .unwrap();

        assert_eq!(
            remote_control.set_controller_grant(initial),
            Ok(SetRemoteControlControllerGrantOutcome::Added),
        );
        assert_eq!(
            remote_control.set_controller_grant(initial),
            Ok(SetRemoteControlControllerGrantOutcome::Unchanged),
        );
        assert_eq!(
            remote_control.set_controller_grant(updated),
            Ok(SetRemoteControlControllerGrantOutcome::Updated { previous: initial }),
        );
        assert_eq!(
            remote_control
                .controller_grants()
                .unwrap()
                .grants_in_identity_hash_order(),
            &[updated]
        );
        assert_eq!(
            remote_control.revoke_controller(updated.controller()),
            Ok(RevokeRemoteControlControllerOutcome::Revoked { grant: updated }),
        );
        assert_eq!(
            remote_control.revoke_controller(updated.controller()),
            Ok(RevokeRemoteControlControllerOutcome::NotFound),
        );
        assert!(remote_control.controller_grants().unwrap().is_empty());
    }

    #[test]
    fn in_place_assembly_initializes_and_configures_the_node() {
        let mut slot = MaybeUninit::uninit();
        let storage: Storage = TestFixedStorage;
        let (node, ManuallyAttached, NoPersistence) = assemble_node_in_place(
            &mut slot,
            PrnsNodeRecipe {
                transport_identity: Some(Zeroizing::new([0x33; IDENTITY_SECRET_KEY_LEN])),
                remote_control: remote_control_service().into(),
                pre_configured_destinations: [PreConfiguredDestination::Plain {
                    app_name: "test",
                    aspects: &["plain"],
                }],
                app_state: crate::runtime::NoRemoteControlHostControls,
                storage,
                request_endpoints: (),
                interfaces: ManuallyAttached,
                persistence: NoPersistence,
                on_event: |_, _| {},
            },
        );

        assert!(node.engine.network_transport_enabled());
        assert_eq!(
            node.engine.held_identity_hashes().len(),
            REMOTE_CONTROL_NODE_IDENTITY_COUNT.saturating_add(1),
        );
        assert_eq!(node.engine.upstream_app_destinations().count(), 3);
    }

    #[test]
    fn group_recipe_registers_its_address_and_shared_key_together() {
        let mut engine = EngineState::<Storage>::default();
        let identity = IdentityHash::new([0x44; 16]);
        let configured = configure_preconfigured_destination::<(), (), Storage>(
            &mut engine,
            PreConfiguredDestination::Group {
                app_name: "test",
                aspects: &["group"],
                identity,
                shared_key: &[0x42; 64],
            },
        )
        .unwrap();
        let expected = PreConfiguredDestination::Group {
            app_name: "test",
            aspects: &["group"],
            identity,
            shared_key: &[0x42; 64],
        }
        .destination_hash()
        .unwrap();
        assert_eq!(configured, expected);
        assert_eq!(
            engine.ingest_send_group(
                crate::engine::CommandId(9),
                crate::engine::SendGroup {
                    destination: configured,
                    payload: crate::engine::SendGroupPayload::new(),
                }
            ),
            crate::engine::CommandOutcome::OwesSendGroup {
                id: crate::engine::CommandId(9),
                send: crate::engine::SendGroup {
                    destination: configured,
                    payload: crate::engine::SendGroupPayload::new(),
                },
            }
        );
    }

    #[test]
    #[should_panic(expected = "no destination serves them")]
    fn declared_endpoints_with_no_serving_destination_fail_loudly() {
        let mut slot = MaybeUninit::uninit();
        let storage: Storage = TestFixedStorage;
        let (_node, ManuallyAttached, NoPersistence) = assemble_node_in_place(
            &mut slot,
            PrnsNodeRecipe {
                transport_identity: None,
                remote_control: remote_control_service().into(),
                pre_configured_destinations: [PreConfiguredDestination::Plain {
                    app_name: "test",
                    aspects: &["plain"],
                }],
                app_state: crate::runtime::NoRemoteControlHostControls,
                storage,
                request_endpoints: Routes,
                interfaces: ManuallyAttached,
                persistence: NoPersistence,
                on_event: |_, _| {},
            },
        );
    }
}
