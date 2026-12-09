//! Delivery of one composed message: Link reuse, retries and settlement.

use std::sync::Arc;

use personal_rns::routing::links::LinkId;
use personal_rns::wire::DestinationHash;

use super::inbound::mark_key_used;
use super::links::{LinkCapacity, LinkSlot};
use super::network::{DirectDeliveryReceipt, RouteKnowledge};
use super::Shared;
use crate::record::{DirectSendFailure, RetryDisposition};

/// Send `exact_wire` until it is proven, a failure is final, or the attempts run out.
/// Every attempt sends the same bytes, so the recipient deduplicates by message ID.
pub(crate) async fn deliver(
    shared: &Arc<Shared>,
    destination: DestinationHash,
    exact_wire: &[u8],
) -> Result<DirectDeliveryReceipt, DirectSendFailure> {
    let mut attempt = 1_u8;
    loop {
        let failure = match deliver_once(shared, destination, exact_wire).await {
            Ok(receipt) => return Ok(receipt),
            Err(failure) => failure,
        };
        match failure.retry_disposition() {
            RetryDisposition::Final => return Err(failure),
            RetryDisposition::Transient if attempt >= shared.limits.delivery_attempts => {
                return Err(failure);
            }
            RetryDisposition::Transient => {}
        }
        attempt = attempt.saturating_add(1);
        tokio::time::sleep(shared.limits.delivery_retry_wait).await;
    }
}

async fn deliver_once(
    shared: &Arc<Shared>,
    destination: DestinationHash,
    exact_wire: &[u8],
) -> Result<DirectDeliveryReceipt, DirectSendFailure> {
    let mut slot = shared.links.lock(destination).await;
    if let Some(reused) = slot.link() {
        match send_on(shared, &mut slot, reused, exact_wire).await {
            Ok(receipt) => return Ok(receipt),
            // A reused Link may have closed while idle; a fresh one is part of this attempt.
            Err(DirectSendFailure::LinkFailed) => {}
            Err(failure) => return Err(failure),
        }
    }
    match shared
        .links
        .reserve(destination, shared.limits.max_open_links)
    {
        LinkCapacity::Available => {}
        LinkCapacity::Evict(idle) => shared.network.close_link(idle).await,
        LinkCapacity::Exhausted => return Err(DirectSendFailure::Busy),
    }
    match shared.network.route(destination).await {
        RouteKnowledge::Known => {}
        RouteKnowledge::Unknown => shared.network.request_path(destination).await?,
    }
    let link = shared.network.establish_link(destination).await?;
    slot.store(link);
    mark_key_used(shared.network.as_ref(), destination).await;
    send_on(shared, &mut slot, link, exact_wire).await
}

async fn send_on(
    shared: &Arc<Shared>,
    slot: &mut LinkSlot,
    link: LinkId,
    exact_wire: &[u8],
) -> Result<DirectDeliveryReceipt, DirectSendFailure> {
    match shared
        .network
        .send_link_packet(link, exact_wire.to_vec())
        .await
    {
        Ok(receipt) => {
            slot.touch();
            Ok(receipt)
        }
        Err(failure) => {
            shared.network.close_link(link).await;
            slot.take();
            Err(failure)
        }
    }
}
