//! Exchange one message each way with a Python LXMF peer over TCP.
//!
//! `PRNS_LXMF_TCP_TARGET` names the peer's TCP server interface, for example
//! `127.0.0.1:4242`. The peer sends `python-to-rust` once it hears this node's
//! announce; this example answers with `rust-to-python` and prints
//! `PRNS_LXMF_LIVE_OK` once both directions are verified and proven.

#![allow(clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use personal_rns::identity::{Zeroizing, IDENTITY_SECRET_KEY_LEN};
use prns_host::{HostConfig, HostRole, IdentityConfig, PersistenceConfig, PrnsLimits};
use prns_host_runtime::owner::OwnedSession;
use prns_host_runtime::{ApplicationEventDispatch, HostEmbedding};
use prns_lxmf::{
    prepare_local_lxmf_destination, DeliveryLimits, DirectLimits, DirectLxmfService, DirectText,
    HistoryLimits, LxmfDelivery, LxmfSnapshot, LxmfVerification, PrnsDirectNetwork,
    SendDirectTextOutcome, PYTHON_DELIVERY_ATTEMPTS, PYTHON_DELIVERY_RETRY_WAIT,
    PYTHON_LINK_IDLE_TIMEOUT,
};

const LOCAL_SECRET: [u8; IDENTITY_SECRET_KEY_LEN] = [0x31; IDENTITY_SECRET_KEY_LEN];
const EXPECTED_FROM_PYTHON: &[u8] = b"python-to-rust";
const SENT_FROM_RUST: &[u8] = b"rust-to-python";
const SEND_TIMESTAMP_UNIX_MS: u64 = 1_700_000_000_123;
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(45);
const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(400);

const LIMITS: DirectLimits = DirectLimits {
    history: HistoryLimits {
        max_outbound_messages: 16,
        max_inbound_messages: 16,
        max_unverified_inbound_messages: 4,
        max_retained_bytes: 64 * 1024,
    },
    delivery: DeliveryLimits {
        max_active_sends: 2,
        max_open_links: 2,
        link_idle_timeout: PYTHON_LINK_IDLE_TIMEOUT,
        delivery_attempts: PYTHON_DELIVERY_ATTEMPTS,
        delivery_retry_wait: PYTHON_DELIVERY_RETRY_WAIT,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    MissingTarget,
    InvalidDestination,
    InvalidLimits,
    NoTokioRuntime,
    PeerTimeout,
    InboundTimeout,
    SendFailed(SendDirectTextOutcome),
    StopTimedOut,
    NodeStopped,
}

/// Wait until a snapshot satisfies `found`, waking on each service change.
async fn wait_for<T>(
    service: &DirectLxmfService,
    timeout: Failure,
    mut found: impl FnMut(&LxmfSnapshot) -> Option<T>,
) -> Result<T, Failure> {
    let mut changes = service.subscribe();
    tokio::time::timeout(COMPLETION_TIMEOUT, async {
        loop {
            if let Some(value) = found(&service.snapshot().await) {
                return Ok(value);
            }
            if changes.changed().await.is_err() {
                return Err(Failure::NodeStopped);
            }
        }
    })
    .await
    .unwrap_or(Err(timeout))
}

async fn complete_exchange(service: &DirectLxmfService) -> Result<(), Failure> {
    let peer = wait_for(service, Failure::PeerTimeout, |snapshot| {
        snapshot.peers.first().map(|peer| peer.destination)
    })
    .await?;
    wait_for(service, Failure::InboundTimeout, |snapshot| {
        snapshot
            .messages
            .iter()
            .any(|message| {
                message.content == EXPECTED_FROM_PYTHON
                    && matches!(
                        message.delivery,
                        LxmfDelivery::Received(receipt)
                            if receipt.verification == LxmfVerification::Verified
                    )
            })
            .then_some(())
    })
    .await?;
    let outcome = service
        .send_direct_text(DirectText {
            destination: peer,
            timestamp_unix_ms: SEND_TIMESTAMP_UNIX_MS,
            title: b"Rust",
            content: SENT_FROM_RUST,
        })
        .await;
    match outcome {
        SendDirectTextOutcome::Delivered { .. } => {}
        other => return Err(Failure::SendFailed(other)),
    }
    println!("PRNS_LXMF_LIVE_OK inbound=verified outbound=proof");
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(failure) = run().await {
        eprintln!("FAILED {failure:?}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Failure> {
    let target = std::env::var("PRNS_LXMF_TCP_TARGET").map_err(|_| Failure::MissingTarget)?;
    let (identity, destination) =
        prepare_local_lxmf_destination(Zeroizing::new(LOCAL_SECRET), "Prns live peer")
            .map_err(|_| Failure::InvalidDestination)?;
    let (pending, callbacks) =
        DirectLxmfService::prepare(identity, LIMITS).map_err(|_| Failure::InvalidLimits)?;
    let event_callbacks = callbacks.clone();
    let owner = OwnedSession::open_with_embedding(
        HostConfig {
            identity: IdentityConfig::GenerateEphemeral,
            persistence: PersistenceConfig::Ephemeral,
            role: HostRole::Endpoint,
            destinations: vec![destination],
            required_capabilities: vec![],
            limits: PrnsLimits::balanced(),
        },
        HostEmbedding {
            on_event: Some(Box::new(move |event| {
                let _outcome = event_callbacks.on_prns_event(&event);
            })),
            accepted_announces: Some(Box::new(callbacks.authenticated_announce_observer())),
            application_events: ApplicationEventDispatch::EmbeddingCallback,
            ..HostEmbedding::default()
        },
    )
    .await
    .map_err(|_| Failure::NodeStopped)?;
    let host = owner.client();
    let attached = host
        .execute(prns_host::HostCommand::AttachTcpClient {
            target,
            bitrate: prns_host::Bitrate::Auto,
        })
        .await;
    if !matches!(
        attached,
        Ok(Ok(prns_host::CommandOutcome::InterfaceAttached { .. }))
    ) {
        owner.stop().await.map_err(|_| Failure::StopTimedOut)?;
        return Err(Failure::NodeStopped);
    }
    let service = pending
        .start(Arc::new(PrnsDirectNetwork::new(host)))
        .map_err(|_| Failure::NoTokioRuntime)?;
    let announcer = service.clone();
    let announce_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(ANNOUNCE_INTERVAL);
        loop {
            interval.tick().await;
            if announcer.announce().await.is_err() {
                return;
            }
        }
    });

    let result = complete_exchange(&service).await;
    announce_task.abort();
    service.stop().await.map_err(|_| Failure::StopTimedOut)?;
    owner.stop().await.map_err(|_| Failure::StopTimedOut)?;
    result
}
