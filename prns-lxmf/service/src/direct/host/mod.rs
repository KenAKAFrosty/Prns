//! [`DirectNetwork`] over a Prns host, and the host's `lxmf.delivery` destination.

use std::vec::Vec;

use personal_rns::identity::{Zeroizing, IDENTITY_SECRET_KEY_LEN};
use personal_rns::routing::links::LinkId;
use personal_rns::runtime::DestinationIdentityRetentionControl;
use personal_rns::wire::DestinationHash;
use prns_host::{
    CommandFailure, CommandOutcome, DeliveryEvidence, DestinationConfig, DestinationIdentityConfig,
    DestinationName, DestinationNameError, HostCommand, IdentityConfig, IdentitySecret,
    SingleDestinationConfig,
};
use prns_host_runtime::owner::{HostClient, SessionError};
use prns_host_runtime::service_scope::{HostServiceScope, HostServiceScopeError};
use prns_lxmf_wire::{
    encode_current_lxmf_announce, AnnounceEncodeError, IDENTITY_PUBLIC_KEY_LENGTH, LXMF_APP_NAME,
    LXMF_DELIVERY_ASPECTS,
};

use super::callbacks::MAX_ANNOUNCE_APP_DATA_BYTES;
use super::identity::LocalLxmfIdentity;
use super::network::{
    DirectDeliveryReceipt, DirectNetwork, DirectNetworkFuture, NetworkAnnounceFailure,
    RouteKnowledge,
};
use crate::record::DirectSendFailure;

type Executed = Result<Result<CommandOutcome, CommandFailure>, DirectSendFailure>;

/// [`DirectNetwork`] over a borrowed host client. The host stays owned by the caller.
#[derive(Clone)]
pub struct PrnsDirectNetwork {
    host: HostClient,
    scope: Option<HostServiceScope>,
}

/// Closes a Link whose establishment finished after its waiter was dropped.
struct UndeliveredLink {
    host: HostClient,
    link: Option<prns_host::LinkId>,
}

impl Drop for UndeliveredLink {
    fn drop(&mut self) {
        let Some(link) = self.link.take() else {
            return;
        };
        if let Ok(services) = self.host.service_client() {
            let _queued = services
                .protocols()
                .close_link(LinkId::new(link.into_bytes()));
        }
    }
}

impl PrnsDirectNetwork {
    /// Use an unrestricted host client.
    #[must_use]
    pub fn new(host: HostClient) -> Self {
        Self { host, scope: None }
    }

    /// Use a service scope, for hosts that switch identities at runtime. The
    /// embedding forwards Link events to the scope and fences it before switching.
    #[must_use]
    pub fn scoped(scope: HostServiceScope) -> Self {
        Self {
            host: scope.host().clone(),
            scope: Some(scope),
        }
    }

    async fn execute(&self, command: HostCommand) -> Executed {
        match &self.scope {
            Some(scope) => scope.execute(command).await.map_err(scope_failure),
            None => self.host.execute(command).await.map_err(session_failure),
        }
    }

    async fn establish_unscoped(&self, destination: prns_host::DestinationHash) -> Executed {
        let host = self.host.clone();
        let (result, mut undelivered) = self
            .host
            .protocol_operation(move |_| async move {
                let result = host
                    .execute(HostCommand::EstablishLink { destination })
                    .await?;
                let undelivered = match &result {
                    Ok(CommandOutcome::LinkEstablished { link_id, .. }) => Some(UndeliveredLink {
                        host,
                        link: Some(*link_id),
                    }),
                    Ok(_) | Err(_) => None,
                };
                Ok::<_, SessionError>((result, undelivered))
            })
            .await
            .and_then(|operation| operation)
            .map_err(session_failure)?;
        if let Some(undelivered) = &mut undelivered {
            undelivered.link = None;
        }
        Ok(result)
    }

    fn close_directly(&self, link: LinkId) {
        if let Ok(services) = self.host.service_client() {
            let _queued = services.protocols().close_link(link);
        }
    }
}

impl DirectNetwork for PrnsDirectNetwork {
    fn route(&self, destination: DestinationHash) -> DirectNetworkFuture<'_, RouteKnowledge> {
        Box::pin(async move {
            let known = self.host.snapshot().await.is_ok_and(|snapshot| {
                snapshot
                    .routes
                    .iter()
                    .any(|route| route.destination.as_bytes() == destination.as_bytes())
            });
            if known {
                RouteKnowledge::Known
            } else {
                RouteKnowledge::Unknown
            }
        })
    }

    fn request_path(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), DirectSendFailure>> {
        Box::pin(async move {
            match self
                .execute(HostCommand::RequestPath {
                    destination: host_destination(destination),
                })
                .await?
            {
                Ok(CommandOutcome::PathDiscovered { .. }) => Ok(()),
                Ok(other) => Err(unexpected_outcome(&other)),
                Err(failure) => Err(command_failure(failure)),
            }
        })
    }

    fn establish_link(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<LinkId, DirectSendFailure>> {
        Box::pin(async move {
            let destination = host_destination(destination);
            let executed = match &self.scope {
                Some(_) => {
                    self.execute(HostCommand::EstablishLink { destination })
                        .await
                }
                None => self.establish_unscoped(destination).await,
            };
            match executed? {
                Ok(CommandOutcome::LinkEstablished { link_id, .. }) => {
                    Ok(LinkId::new(link_id.into_bytes()))
                }
                Ok(other) => Err(unexpected_outcome(&other)),
                Err(failure) => Err(command_failure(failure)),
            }
        })
    }

    fn send_link_packet(
        &self,
        link: LinkId,
        packet: Vec<u8>,
    ) -> DirectNetworkFuture<'_, Result<DirectDeliveryReceipt, DirectSendFailure>> {
        Box::pin(async move {
            match self
                .execute(HostCommand::SendLinkPacket {
                    link_id: prns_host::LinkId::new(*link.as_bytes()),
                    payload: packet,
                })
                .await?
            {
                Ok(CommandOutcome::PacketDelivered {
                    rtt_millis,
                    evidence:
                        DeliveryEvidence::ExplicitProof(_) | DeliveryEvidence::ImplicitProof(_),
                }) => Ok(DirectDeliveryReceipt { rtt_millis }),
                Ok(other) => Err(unexpected_outcome(&other)),
                Err(failure) => Err(command_failure(failure)),
            }
        })
    }

    fn close_link(&self, link: LinkId) -> DirectNetworkFuture<'_, ()> {
        Box::pin(async move {
            let host_link = prns_host::LinkId::new(*link.as_bytes());
            if let Some(scope) = &self.scope {
                if !scope.owns_link(host_link) {
                    return;
                }
            }
            match self
                .execute(HostCommand::CloseLink { link_id: host_link })
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => self.close_directly(link),
            }
        })
    }

    fn destination_public_key(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Option<[u8; IDENTITY_PUBLIC_KEY_LENGTH]>> {
        Box::pin(async move {
            self.host
                .destination_public_key(host_destination(destination))
                .await
                .ok()
                .flatten()
        })
    }

    fn mark_destination_used(&self, destination: DestinationHash) -> DirectNetworkFuture<'_, ()> {
        Box::pin(async move {
            let Ok(services) = self.host.service_client() else {
                return;
            };
            let _retention = services
                .protocols()
                .mark_destination_used(destination)
                .await;
        })
    }

    fn announce(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), NetworkAnnounceFailure>> {
        Box::pin(async move {
            let executed = self
                .execute(HostCommand::Announce {
                    destination: host_destination(destination),
                    interface: None,
                })
                .await;
            let failure = match executed {
                Ok(Ok(CommandOutcome::Announced)) => return Ok(()),
                Ok(Ok(other)) => unexpected_outcome(&other),
                Ok(Err(failure)) => command_failure(failure),
                Err(failure) => failure,
            };
            Err(match failure {
                DirectSendFailure::Busy => NetworkAnnounceFailure::Busy,
                DirectSendFailure::LocalNodeStopped => NetworkAnnounceFailure::LocalNodeStopped,
                DirectSendFailure::NoRoute
                | DirectSendFailure::LinkFailed
                | DirectSendFailure::DeliveryTimedOut
                | DirectSendFailure::HostRefused => NetworkAnnounceFailure::Refused,
            })
        })
    }
}

fn host_destination(destination: DestinationHash) -> prns_host::DestinationHash {
    prns_host::DestinationHash::new(*destination.as_bytes())
}

fn unexpected_outcome(_outcome: &CommandOutcome) -> DirectSendFailure {
    DirectSendFailure::HostRefused
}

pub(crate) fn session_failure(error: SessionError) -> DirectSendFailure {
    match error {
        SessionError::Busy => DirectSendFailure::Busy,
        SessionError::Stopped
        | SessionError::Start(_)
        | SessionError::Stop(_)
        | SessionError::LifecycleUnavailable => DirectSendFailure::LocalNodeStopped,
        SessionError::RestrictedCapability | SessionError::Snapshot(_) => {
            DirectSendFailure::HostRefused
        }
    }
}

pub(crate) fn scope_failure(error: HostServiceScopeError) -> DirectSendFailure {
    match error {
        HostServiceScopeError::Capacity => DirectSendFailure::Busy,
        HostServiceScopeError::Fenced | HostServiceScopeError::RecoveryRequired => {
            DirectSendFailure::LocalNodeStopped
        }
        HostServiceScopeError::InvalidLimits
        | HostServiceScopeError::NotDrained
        | HostServiceScopeError::WrongOwner => DirectSendFailure::HostRefused,
        HostServiceScopeError::Session(error) => session_failure(error),
    }
}

pub(crate) fn command_failure(failure: CommandFailure) -> DirectSendFailure {
    match failure {
        CommandFailure::NodeStopped => DirectSendFailure::LocalNodeStopped,
        CommandFailure::Busy
        | CommandFailure::LinkBusy
        | CommandFailure::ChannelWindowFull
        | CommandFailure::ResourceTableFull => DirectSendFailure::Busy,
        CommandFailure::UnknownDestination
        | CommandFailure::NoRouteToDestination
        | CommandFailure::NotDirectlyReachable => DirectSendFailure::NoRoute,
        CommandFailure::DeliveryTimedOut => DirectSendFailure::DeliveryTimedOut,
        CommandFailure::UnknownLink
        | CommandFailure::LinkNotActive
        | CommandFailure::LinkClosed
        | CommandFailure::PacketCulled
        | CommandFailure::WriteFailed { .. }
        | CommandFailure::ConnectFailed { .. }
        | CommandFailure::DeviceUnavailable { .. }
        | CommandFailure::BackendFailed { .. } => DirectSendFailure::LinkFailed,
        CommandFailure::PayloadTooLarge
        | CommandFailure::NotSingleDestination
        | CommandFailure::AnnounceAppDataTooLong
        | CommandFailure::UnknownInterface
        | CommandFailure::InvalidBitrate
        | CommandFailure::BindFailed { .. }
        | CommandFailure::UnsupportedByBackend
        | CommandFailure::EntropyUnavailable
        | CommandFailure::NotLinkInitiator
        | CommandFailure::IdentityNotHeld
        | CommandFailure::UnknownRequestHandler
        | CommandFailure::RequestPolicyNotAllowList
        | CommandFailure::RequestAllowListFull
        | CommandFailure::ResourceMetadataTooLarge
        | CommandFailure::ResourceRejectedByPeer
        | CommandFailure::ResourceSequencingFailed
        | CommandFailure::ResourcePredecessorFailed
        | CommandFailure::ChannelUntrackable
        | CommandFailure::InvalidChannelMessageType
        | CommandFailure::InvalidConfiguration { .. }
        | CommandFailure::ResourceUploadCancelled
        | CommandFailure::ResourceEarlyEof
        | CommandFailure::ResourceLengthOverrun
        | CommandFailure::PermissionDenied { .. }
        | CommandFailure::ResponseTooLarge
        | CommandFailure::ResponseCancelledBySender
        | CommandFailure::ResponseHashmapBeyondPartCount
        | CommandFailure::ResponseHashmapSkipsAhead
        | CommandFailure::ResponseHashmapTooLong
        | CommandFailure::ResponseHashmapRagged
        | CommandFailure::ResponseRetriesExhausted
        | CommandFailure::ResponseLinkVanished
        | CommandFailure::ResponseTransferUnopenable
        | CommandFailure::ResponseTransferCorrupt
        | CommandFailure::ResponseProofUnsendable
        | CommandFailure::ResponseDecompressionFailed
        | CommandFailure::ResponseDecompressionTimedOut
        | CommandFailure::ResponseOpenTimedOut
        | CommandFailure::ResponseMetadataOverrun => DirectSendFailure::HostRefused,
    }
}

/// Why the `lxmf.delivery` destination configuration was not built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LxmfDestinationError {
    /// The host refused the destination name.
    #[error("the host refused the lxmf.delivery name: {0:?}")]
    HostName(DestinationNameError),
    /// The display name cannot be announced.
    #[error(transparent)]
    Announce(#[from] AnnounceEncodeError),
}

/// Build the signer and a host destination with its own identity, announcing `display_name`.
pub fn prepare_local_lxmf_destination(
    identity: Zeroizing<[u8; IDENTITY_SECRET_KEY_LEN]>,
    display_name: &str,
) -> Result<(LocalLxmfIdentity, DestinationConfig), LxmfDestinationError> {
    prepare_lxmf_destination(
        &identity,
        DestinationIdentityConfig::Dedicated(IdentityConfig::Existing(IdentitySecret::new(
            *identity,
        ))),
        display_name,
    )
}

/// Build the signer and a host destination that uses the host's identity.
/// `host_identity` must be the identity the host was configured with.
pub fn prepare_host_lxmf_destination(
    host_identity: &[u8; IDENTITY_SECRET_KEY_LEN],
    display_name: &str,
) -> Result<(LocalLxmfIdentity, DestinationConfig), LxmfDestinationError> {
    prepare_lxmf_destination(
        host_identity,
        DestinationIdentityConfig::HostIdentity,
        display_name,
    )
}

fn prepare_lxmf_destination(
    secret: &[u8; IDENTITY_SECRET_KEY_LEN],
    identity: DestinationIdentityConfig,
    display_name: &str,
) -> Result<(LocalLxmfIdentity, DestinationConfig), LxmfDestinationError> {
    let mut announce = [0_u8; MAX_ANNOUNCE_APP_DATA_BYTES];
    let announce_len = encode_current_lxmf_announce(display_name.as_bytes(), &mut announce)?;
    let name = DestinationName::try_new(
        LXMF_APP_NAME,
        LXMF_DELIVERY_ASPECTS
            .iter()
            .map(|aspect| (*aspect).to_owned()),
    )
    .map_err(LxmfDestinationError::HostName)?;
    let mut destination = SingleDestinationConfig::new(name, identity);
    destination.announce_app_data = announce[..announce_len].to_vec();
    destination.maximum_request_bytes = Some(0);
    Ok((
        LocalLxmfIdentity::from_secret_bytes(secret),
        DestinationConfig::Single(destination),
    ))
}

#[cfg(test)]
mod tests;
