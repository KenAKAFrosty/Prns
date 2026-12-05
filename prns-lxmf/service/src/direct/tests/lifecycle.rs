use std::future::Future;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use super::fake::{Call, FakeNetwork};
use super::{identity, Harness, LIMITS, WAIT};
use crate::direct::{
    DirectServiceStopError, DirectText, SendDirectTextOutcome, SendRefusal, STOP_JOIN_TIMEOUT,
};
use crate::health::LxmfHealthState;
use crate::record::{DirectSendFailure, LocalRecordId, LxmfDelivery};

#[tokio::test]
async fn stop_fails_sending_records_and_closes_pooled_links() {
    let harness = Harness::start(LIMITS).await;
    let first = identity(2);
    let second = identity(3);
    harness.learn_peer(&first, b"").await;
    harness.learn_peer(&second, b"").await;
    assert!(matches!(
        harness
            .service
            .send_direct_text(DirectText {
                destination: first.destination(),
                timestamp_unix_ms: 1,
                title: b"",
                content: b"pooled",
            })
            .await,
        SendDirectTextOutcome::Delivered { .. }
    ));
    harness.network.hold_sends.store(true, Ordering::SeqCst);
    let sender = harness.service.clone();
    let destination = second.destination();
    let pending = tokio::spawn(async move {
        sender
            .send_direct_text(DirectText {
                destination,
                timestamp_unix_ms: 2,
                title: b"",
                content: b"held",
            })
            .await
    });
    harness
        .wait_until(|snapshot| snapshot.messages.len() == 2)
        .await;
    tokio::time::timeout(WAIT, async {
        while harness.network.calls().len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    harness.service.stop().await.unwrap();
    assert_eq!(
        pending.await.unwrap(),
        SendDirectTextOutcome::Failed {
            local_record_id: LocalRecordId::new(2),
            failure: DirectSendFailure::LocalNodeStopped,
        }
    );
    let snapshot = harness.service.snapshot().await;
    assert_eq!(snapshot.health.state, LxmfHealthState::Stopped);
    assert_eq!(
        snapshot.messages[1].delivery,
        LxmfDelivery::Failed(DirectSendFailure::LocalNodeStopped)
    );
    let mut closed: Vec<_> = harness
        .network
        .calls()
        .into_iter()
        .filter(|call| matches!(call, Call::Close(_)))
        .collect();
    closed.sort_by_key(|call| format!("{call:?}"));
    assert_eq!(
        closed,
        [
            Call::Close(FakeNetwork::link(1)),
            Call::Close(FakeNetwork::link(2))
        ]
    );
    assert_eq!(
        harness
            .service
            .send_direct_text(DirectText {
                destination: first.destination(),
                timestamp_unix_ms: 3,
                title: b"",
                content: b"",
            })
            .await,
        SendDirectTextOutcome::Refused(SendRefusal::LocalNodeStopped)
    );
}

#[tokio::test]
async fn cancelled_stop_keeps_the_join_for_a_retry() {
    let harness = Harness::start(LIMITS).await;
    let history = harness.service.history.lock().await;
    let mut first = Box::pin(harness.service.stop());
    std::future::poll_fn(|context| {
        assert!(first.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(first);
    assert!(!harness.service.lifecycle.tasks().is_empty());
    drop(history);
    harness.service.stop().await.unwrap();
    assert!(harness.service.lifecycle.tasks().is_empty());
    assert_eq!(harness.service.stop().await, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn stop_timeout_keeps_the_worker_for_a_retry() {
    let harness = Harness::start(LIMITS).await;
    let history = harness.service.history.lock().await;
    assert_eq!(
        tokio::time::timeout(
            STOP_JOIN_TIMEOUT + Duration::from_secs(1),
            harness.service.stop()
        )
        .await,
        Ok(Err(DirectServiceStopError::JoinTimedOut))
    );
    assert!(!harness.service.lifecycle.tasks().is_empty());
    drop(history);
    assert_eq!(harness.service.stop().await, Ok(()));
}

#[tokio::test]
async fn panicked_send_is_reported_by_every_stop() {
    let harness = Harness::start(LIMITS).await;
    let peer = identity(2);
    harness.learn_peer(&peer, b"").await;
    harness.network.panic_on_send.store(true, Ordering::SeqCst);
    assert_eq!(
        harness
            .service
            .send_direct_text(DirectText {
                destination: peer.destination(),
                timestamp_unix_ms: 1,
                title: b"",
                content: b"",
            })
            .await,
        SendDirectTextOutcome::Failed {
            local_record_id: LocalRecordId::new(1),
            failure: DirectSendFailure::LocalNodeStopped,
        }
    );
    assert_eq!(
        [harness.service.stop().await, harness.service.stop().await],
        [
            Err(DirectServiceStopError::WorkerFailed),
            Err(DirectServiceStopError::WorkerFailed)
        ]
    );
}
