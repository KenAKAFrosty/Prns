use std::sync::atomic::Ordering;

use prns_lxmf_wire::{BasicLxmfComposeError, MAX_LXMF_TIMESTAMP_UNIX_MS};

use super::fake::{Call, FakeNetwork, RECEIPT};
use super::{compose, identity, link_event, Harness, LIMITS, WAIT};
use crate::direct::{
    DeliveryLimits, DirectLimits, DirectText, HistoryLimits, SendDirectTextOutcome, SendRefusal,
};
use crate::record::{DirectSendFailure, LocalRecordId, LxmfDelivery};

fn text(
    destination: personal_rns::wire::DestinationHash,
    timestamp_unix_ms: u64,
) -> DirectText<'static> {
    DirectText {
        destination,
        timestamp_unix_ms,
        title: b"title",
        content: b"content",
    }
}

#[tokio::test]
async fn sends_to_one_peer_reuse_one_link() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    for (timestamp, record) in [(1, 1), (2, 2)] {
        assert_eq!(
            harness
                .service
                .send_direct_text(text(peer.destination(), timestamp))
                .await,
            SendDirectTextOutcome::Delivered {
                local_record_id: LocalRecordId::new(record)
            }
        );
    }
    let link = FakeNetwork::link(1);
    let wires: Vec<_> = harness
        .service
        .snapshot()
        .await
        .messages
        .into_iter()
        .map(|message| message.exact_wire)
        .collect();
    assert_eq!(
        harness.network.calls(),
        [
            Call::Establish(peer.destination()),
            Call::Send(link, wires[0].clone()),
            Call::Send(link, wires[1].clone()),
        ]
    );
    harness.service.stop().await.unwrap();
    assert_eq!(harness.network.calls().last(), Some(&Call::Close(link)));
}

#[tokio::test(start_paused = true)]
async fn idle_link_closes_after_the_idle_timeout() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 1))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    tokio::time::sleep(LIMITS.delivery.link_idle_timeout * 2).await;
    assert_eq!(
        harness.network.calls().last(),
        Some(&Call::Close(FakeNetwork::link(1)))
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn transient_failure_resends_the_same_bytes_on_a_fresh_link() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    harness
        .network
        .script_sends([Err(DirectSendFailure::DeliveryTimedOut), Ok(RECEIPT)]);
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 1))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    let wire = harness.service.snapshot().await.messages[0]
        .exact_wire
        .clone();
    assert_eq!(
        harness.network.calls(),
        [
            Call::Establish(peer.destination()),
            Call::Send(FakeNetwork::link(1), wire.clone()),
            Call::Close(FakeNetwork::link(1)),
            Call::Establish(peer.destination()),
            Call::Send(FakeNetwork::link(2), wire),
        ]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn attempts_are_bounded_and_the_last_failure_is_kept() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    harness.network.script_sends([
        Err(DirectSendFailure::NoRoute),
        Err(DirectSendFailure::Busy),
        Err(DirectSendFailure::DeliveryTimedOut),
    ]);
    let failed = SendDirectTextOutcome::Failed {
        local_record_id: LocalRecordId::new(1),
        failure: DirectSendFailure::DeliveryTimedOut,
    };
    assert_eq!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 1))
            .await,
        failed
    );
    let sends = harness
        .network
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::Send(..)))
        .count();
    assert_eq!(sends, usize::from(LIMITS.delivery.delivery_attempts));
    assert_eq!(
        harness.service.snapshot().await.messages[0].delivery,
        LxmfDelivery::Failed(DirectSendFailure::DeliveryTimedOut)
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn final_failure_is_not_retried() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    harness
        .network
        .script_sends([Err(DirectSendFailure::HostRefused)]);
    assert_eq!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 1))
            .await,
        SendDirectTextOutcome::Failed {
            local_record_id: LocalRecordId::new(1),
            failure: DirectSendFailure::HostRefused,
        }
    );
    assert_eq!(harness.network.calls().len(), 3);
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn stale_reused_link_is_replaced_within_one_attempt() {
    let harness = Harness::start(DirectLimits {
        delivery: DeliveryLimits {
            delivery_attempts: 1,
            ..LIMITS.delivery
        },
        ..LIMITS
    })
    .await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 1))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    harness
        .network
        .script_sends([Err(DirectSendFailure::LinkFailed), Ok(RECEIPT)]);
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 2))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    let calls = harness.network.calls();
    assert_eq!(
        calls[2..]
            .iter()
            .map(|call| match call {
                Call::Establish(_) => "establish",
                Call::Send(..) => "send",
                Call::Close(_) => "close",
            })
            .collect::<Vec<_>>(),
        ["send", "close", "establish", "send"]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn open_links_are_bounded_by_closing_the_least_recently_used() {
    let harness = Harness::start(DirectLimits {
        delivery: DeliveryLimits {
            max_active_sends: 1,
            max_open_links: 1,
            ..LIMITS.delivery
        },
        ..LIMITS
    })
    .await;
    let first = identity(2);
    let second = identity(3);
    harness.learn_peer(&first, &[]).await;
    harness.learn_peer(&second, &[]).await;
    for (peer, timestamp) in [(&first, 1), (&second, 2)] {
        assert!(matches!(
            harness
                .service
                .send_direct_text(text(peer.destination(), timestamp))
                .await,
            SendDirectTextOutcome::Delivered { .. }
        ));
    }
    let calls = harness.network.calls();
    assert_eq!(
        calls[2..4],
        [
            Call::Close(FakeNetwork::link(1)),
            Call::Establish(second.destination()),
        ]
    );
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn only_a_parsed_stamp_cost_refuses_a_send() {
    let harness = Harness::start(LIMITS).await;
    let costly = identity(2);
    let unreadable = identity(3);
    harness
        .learn_peer(&costly, &[0x93, 0xc4, 0x01, b'a', 0x08, 0x90])
        .await;
    harness
        .learn_peer(&unreadable, &[0x92, 0xc4, 0x01, b'b', 0xa1, b'x'])
        .await;
    assert_eq!(
        harness
            .service
            .send_direct_text(text(costly.destination(), 1))
            .await,
        SendDirectTextOutcome::Refused(SendRefusal::RecipientRequiresStamp { cost: 8 })
    );
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(unreadable.destination(), 2))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn unsendable_messages_are_refused_before_admission() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    let long = [b'x'; 400];
    let outcomes = [
        harness
            .service
            .send_direct_text(text(harness.local(), 1))
            .await,
        harness
            .service
            .send_direct_text(DirectText {
                content: &long,
                ..text(peer.destination(), 1)
            })
            .await,
        harness
            .service
            .send_direct_text(text(peer.destination(), MAX_LXMF_TIMESTAMP_UNIX_MS + 1))
            .await,
    ];
    assert_eq!(
        outcomes,
        [
            SendDirectTextOutcome::Refused(SendRefusal::RecipientIsLocal),
            SendDirectTextOutcome::Refused(SendRefusal::NeedsResource { wire_bytes: 517 }),
            SendDirectTextOutcome::Refused(SendRefusal::InvalidMessage(
                BasicLxmfComposeError::TimestampTooLarge {
                    actual: MAX_LXMF_TIMESTAMP_UNIX_MS + 1,
                    maximum: MAX_LXMF_TIMESTAMP_UNIX_MS,
                }
            )),
        ]
    );
    assert!(harness.service.snapshot().await.messages.is_empty());
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn outbound_quota_leaves_room_for_inbound_messages() {
    let harness = Harness::start(DirectLimits {
        history: HistoryLimits {
            max_outbound_messages: 1,
            ..LIMITS.history
        },
        delivery: DeliveryLimits {
            max_active_sends: 1,
            ..LIMITS.delivery
        },
    })
    .await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    harness.network.learn_key(&peer);
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 1))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    assert_eq!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 2))
            .await,
        SendDirectTextOutcome::HistoryFull
    );
    let wire = compose(&peer, harness.local(), 3, b"inbound");
    harness
        .callbacks
        .on_prns_event(&link_event(harness.local(), &wire));
    harness
        .wait_until(|snapshot| snapshot.messages.len() == 2)
        .await;
    harness.service.stop().await.unwrap();
}

#[tokio::test]
async fn dropping_the_caller_does_not_release_its_send_slot() {
    let harness = Harness::start(DirectLimits {
        delivery: DeliveryLimits {
            max_active_sends: 1,
            ..LIMITS.delivery
        },
        ..LIMITS
    })
    .await;
    let peer = identity(2);
    harness.learn_peer(&peer, &[]).await;
    harness.network.hold_sends.store(true, Ordering::SeqCst);
    let sender = harness.service.clone();
    let destination = peer.destination();
    let waiter = tokio::spawn(async move { sender.send_direct_text(text(destination, 1)).await });
    tokio::time::timeout(WAIT, async {
        while harness.network.calls().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    waiter.abort();
    let _aborted = waiter.await;
    assert_eq!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 2))
            .await,
        SendDirectTextOutcome::Refused(SendRefusal::Busy)
    );
    harness.network.hold_sends.store(false, Ordering::SeqCst);
    harness.network.released.notify_waiters();
    harness
        .wait_until(|snapshot| snapshot.messages[0].delivery == LxmfDelivery::Delivered)
        .await;
    tokio::time::timeout(WAIT, async {
        while !harness.service.lifecycle.attempts().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        harness
            .service
            .send_direct_text(text(peer.destination(), 3))
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    harness.service.stop().await.unwrap();
}
