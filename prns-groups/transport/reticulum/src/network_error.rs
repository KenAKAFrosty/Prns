use prns_host::CommandFailure;
#[cfg(feature = "network")]
use prns_host_runtime::{owner::SessionError, service_scope::HostServiceScopeError};

/// Carrier failures preserve the distinction between unavailable transport and
/// invalid local configuration. None of these failures establish group delivery.
///
/// The Reticulum host and runtime failures below implement neither `Display`
/// nor `Error`, so their messages show their `Debug` form.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetworkError {
    #[error("transport limits are invalid")]
    InvalidLimits,
    #[error("peer address is invalid")]
    InvalidPeer,
    #[error("peer is not configured")]
    UnknownPeer,
    #[error("allocation failed")]
    Allocation,
    #[error("frame exceeds the transport limit")]
    FrameTooLarge,
    #[error("request timed out")]
    Timeout,
    #[error("remote identity does not match the peer")]
    IdentityMismatch,
    #[error("Link closed")]
    Closed,
    #[error("host returned an unexpected outcome")]
    UnexpectedOutcome,
    #[cfg(feature = "network")]
    #[error("path request failed: {0:?}")]
    Path(personal_rns::runtime::RequestPathError),
    #[cfg(feature = "network")]
    #[error("Link establishment failed: {0:?}")]
    Establish(personal_rns::SendError<personal_rns::engine::EstablishLinkFailure>),
    #[cfg(feature = "network")]
    #[error("Link identification failed: {0:?}")]
    Identify(personal_rns::SendError<personal_rns::engine::IdentifyFailure>),
    #[cfg(feature = "network")]
    #[error("Link request failed: {0:?}")]
    Request(personal_rns::SendError<personal_rns::engine::SendRequestFailure>),
    #[cfg(feature = "network")]
    #[error("host session failed: {0:?}")]
    Session(SessionError),
    #[cfg(feature = "network")]
    #[error("host service scope failed: {0:?}")]
    Scope(HostServiceScopeError),
    #[error("host command failed: {0:?}")]
    Command(CommandFailure),
}
