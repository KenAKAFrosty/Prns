//! LXMF direct delivery for Prns applications.
//!
//! [`DirectLxmfService`] sends and receives LXMF messages that fit one Reticulum
//! Link packet, over any [`DirectNetwork`]. With the `tokio-host` feature,
//! [`PrnsDirectNetwork`] implements that seam over a Prns host. The crate
//! README lists what is and is not supported.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::panic, clippy::unwrap_used))]

pub use prns_lxmf_wire as wire;

mod direct;
mod health;
mod record;

#[cfg(feature = "tokio-host")]
pub use direct::{
    prepare_host_lxmf_destination, prepare_local_lxmf_destination, LxmfDestinationError,
    PrnsDirectNetwork,
};
pub use direct::{
    CallbackOutcome, DeleteMessageOutcome, DeliveryLimits, DirectDeliveryReceipt, DirectLimit,
    DirectLimits, DirectLimitsError, DirectLxmfService, DirectNetwork, DirectNetworkFuture,
    DirectServiceStartError, DirectServiceStopError, DirectText, HistoryLimits, LocalLxmfIdentity,
    LxmfCallbacks, LxmfPeer, LxmfSnapshot, NetworkAnnounceFailure, PendingDirectLxmfService,
    RouteKnowledge, SendDirectTextOutcome, SendRefusal, DIRECT_JOB_CAPACITY,
    DISCOVERED_PEER_CAPACITY, DISCOVERED_PEER_MAX_AGE, MAX_ANNOUNCE_APP_DATA_BYTES,
    MAX_DISPLAY_NAME_BYTES, PYTHON_DELIVERY_ATTEMPTS, PYTHON_DELIVERY_RETRY_WAIT,
    PYTHON_LINK_IDLE_TIMEOUT, RECIPIENT_RESOLUTION_TIMEOUT, STOP_JOIN_TIMEOUT,
};
pub use health::{InboundRejection, LxmfHealth, LxmfHealthState};
pub use record::{
    DirectSendFailure, InboundCarrier, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfDirection,
    LxmfMessage, LxmfTimestamp, LxmfVerification,
};
