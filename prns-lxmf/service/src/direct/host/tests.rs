use personal_rns::identity::{PrivateIdentityMaterial, Zeroizing};
use personal_rns::routing::announce::derive_single_destination_hash;
use prns_host::{
    CommandFailure, DestinationConfig, DestinationIdentityConfig, SingleDestinationConfig,
};
use prns_host_runtime::owner::SessionError;
use prns_host_runtime::service_scope::HostServiceScopeError;
use prns_lxmf_wire::{LXMF_APP_NAME, LXMF_DELIVERY_ASPECTS};

use super::{
    command_failure, prepare_host_lxmf_destination, prepare_local_lxmf_destination, scope_failure,
    session_failure,
};
use crate::record::DirectSendFailure;

#[test]
fn host_failures_keep_their_retry_meaning() {
    assert_eq!(
        [
            command_failure(CommandFailure::NoRouteToDestination),
            command_failure(CommandFailure::LinkNotActive),
            command_failure(CommandFailure::DeliveryTimedOut),
            command_failure(CommandFailure::Busy),
            command_failure(CommandFailure::PayloadTooLarge),
            command_failure(CommandFailure::NodeStopped),
            session_failure(SessionError::Busy),
            session_failure(SessionError::Stopped),
            scope_failure(HostServiceScopeError::Capacity),
            scope_failure(HostServiceScopeError::Fenced),
            scope_failure(HostServiceScopeError::WrongOwner),
        ],
        [
            DirectSendFailure::NoRoute,
            DirectSendFailure::LinkFailed,
            DirectSendFailure::DeliveryTimedOut,
            DirectSendFailure::Busy,
            DirectSendFailure::HostRefused,
            DirectSendFailure::LocalNodeStopped,
            DirectSendFailure::Busy,
            DirectSendFailure::LocalNodeStopped,
            DirectSendFailure::Busy,
            DirectSendFailure::LocalNodeStopped,
            DirectSendFailure::HostRefused,
        ]
    );
}

fn single(config: DestinationConfig) -> SingleDestinationConfig {
    let DestinationConfig::Single(single) = config else {
        panic!("lxmf.delivery is a single destination");
    };
    single
}

#[test]
fn destinations_sign_with_the_identity_that_owns_them() {
    let secret = [0x44; 64];
    let expected = derive_single_destination_hash(
        &PrivateIdentityMaterial::from_bytes(secret).identity_hash(),
        LXMF_APP_NAME,
        LXMF_DELIVERY_ASPECTS,
    )
    .unwrap();
    let (local, dedicated) = prepare_local_lxmf_destination(Zeroizing::new(secret), "Ann").unwrap();
    let (host, shared) = prepare_host_lxmf_destination(&secret, "Ann").unwrap();
    assert_eq!(
        [local.destination(), host.destination()],
        [expected, expected]
    );
    let (dedicated, shared) = (single(dedicated), single(shared));
    assert!(matches!(
        dedicated.identity,
        DestinationIdentityConfig::Dedicated(prns_host::IdentityConfig::Existing(_))
    ));
    assert!(matches!(
        shared.identity,
        DestinationIdentityConfig::HostIdentity
    ));
    for config in [dedicated, shared] {
        assert_eq!(
            (config.announce_app_data, config.maximum_request_bytes),
            (b"\x93\xc4\x03Ann\xc0\x90".to_vec(), Some(0))
        );
    }
}
