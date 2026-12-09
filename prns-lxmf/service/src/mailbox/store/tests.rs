//! Mailbox transactions against an in-memory database.

use std::vec::Vec;

use personal_rns::interfaces::InterfaceId;
use prns_lxmf_wire::MessageView;
use redb::backends::InMemoryBackend;
use redb::Database;

use super::{execute_mailbox_request, initialize_mailbox, validate_mailbox};
use crate::direct::tests::{compose, identity};
use crate::direct::{DeleteMessageOutcome, WIRE_LIMITS};
use crate::mailbox::error::{MailboxCorruption, MailboxFailure, MailboxQuota};
use crate::mailbox::format::{
    MetaKey, OutboundState, RecordState, StoredRecord, META, QUEUED, RECORDS, RECORD_METADATA_BYTES,
};
use crate::mailbox::limits::{MailboxLimits, MailboxLimitsError};
use crate::mailbox::request::{
    AttemptCompletion, AttemptKey, CancelOutcome, ConversationQuery, InboundInsert, MailboxQuery,
    MailboxRequest, QueuedAttempt, Reply, Request, RetryOutcome,
};
use crate::record::{
    DirectSendFailure, InboundCarrier, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfDirection,
    LxmfMessage, LxmfTimestamp, LxmfVerification,
};

const LOCAL: u8 = 1;

const LIMITS: MailboxLimits = MailboxLimits {
    max_outbound_records: 3,
    max_inbound_records: 3,
    max_unverified_inbound_records: 1,
    max_page_rows: 2,
};

const ROOMY: MailboxLimits = MailboxLimits {
    max_outbound_records: 16,
    max_inbound_records: 16,
    max_unverified_inbound_records: 16,
    max_page_rows: 16,
};

const VERIFIED: InboundReceipt = InboundReceipt {
    verification: LxmfVerification::Verified,
    carrier: InboundCarrier::Link,
    source_interface: InterfaceId::new([7; 8]),
};

const UNVERIFIED: InboundReceipt = InboundReceipt {
    verification: LxmfVerification::SourceUnknown,
    carrier: InboundCarrier::Opportunistic,
    source_interface: InterfaceId::new([8; 8]),
};

const EVERYTHING: MailboxQuery = MailboxQuery {
    direction: None,
    peer: None,
    before: None,
    limit: u32::MAX,
};

/// One composed message and the facts it was composed from.
struct Sample {
    from: u8,
    to: u8,
    second: u64,
    content: &'static [u8],
    wire: Vec<u8>,
}

impl Sample {
    fn new(from: u8, to: u8, second: u64, content: &'static [u8]) -> Self {
        Self {
            from,
            to,
            second,
            content,
            wire: compose(
                &identity(from),
                identity(to).destination(),
                second * 1_000,
                content,
            ),
        }
    }

    fn message(&self, id: u64, delivery: LxmfDelivery) -> LxmfMessage {
        LxmfMessage {
            local_record_id: LocalRecordId::new(id),
            message_id: MessageView::parse_complete(&self.wire, WIRE_LIMITS)
                .unwrap()
                .message_id(),
            source: identity(self.from).destination(),
            destination: identity(self.to).destination(),
            timestamp: LxmfTimestamp::UnixMillis(self.second * 1_000),
            title: b"t".to_vec(),
            content: self.content.to_vec(),
            exact_wire: self.wire.clone(),
            delivery,
        }
    }

    fn attempt(&self, id: u64, generation: u64) -> QueuedAttempt {
        QueuedAttempt {
            key: key(id, generation),
            destination: identity(self.to).destination(),
            exact_wire: self.wire.clone(),
        }
    }
}

fn sent(to: u8, second: u64) -> Sample {
    Sample::new(LOCAL, to, second, b"out")
}

fn received(from: u8, second: u64) -> Sample {
    Sample::new(from, LOCAL, second, b"in")
}

fn key(id: u64, generation: u64) -> AttemptKey {
    AttemptKey {
        local_record_id: LocalRecordId::new(id),
        generation,
    }
}

fn empty_database() -> Database {
    Database::builder()
        .create_with_backend(InMemoryBackend::new())
        .unwrap()
}

fn create(limits: MailboxLimits) -> Database {
    let database = empty_database();
    let write = database.begin_write().unwrap();
    initialize_mailbox(&write, limits).unwrap();
    write.commit().unwrap();
    database
}

fn run(database: &Database, request: Request) -> Result<Reply, MailboxFailure> {
    execute_mailbox_request(database, MailboxRequest(request)).map(|reply| reply.0)
}

fn queue(database: &Database, sample: &Sample) -> Result<Reply, MailboxFailure> {
    run(
        database,
        Request::InsertOutbound {
            exact_wire: sample.wire.clone(),
        },
    )
}

fn receive(
    database: &Database,
    sample: &Sample,
    receipt: InboundReceipt,
) -> Result<Reply, MailboxFailure> {
    run(
        database,
        Request::InsertInbound {
            exact_wire: sample.wire.clone(),
            receipt,
        },
    )
}

fn complete(database: &Database, id: u64, generation: u64, completion: AttemptCompletion) {
    assert_eq!(
        run(
            database,
            Request::CompleteAttempt {
                key: key(id, generation),
                completion,
            },
        ),
        Ok(Reply::Completed)
    );
}

fn list(database: &Database, query: MailboxQuery) -> Vec<LxmfMessage> {
    let Ok(Reply::Messages(messages)) = run(database, Request::List(query)) else {
        panic!("list failed");
    };
    messages
}

fn ids(messages: &[LxmfMessage]) -> Vec<u64> {
    messages
        .iter()
        .map(|message| message.local_record_id.get())
        .collect()
}

fn replay(database: &Database, after: Option<u64>) -> Result<Reply, MailboxFailure> {
    run(
        database,
        Request::Replay {
            after: after.map(LocalRecordId::new),
            limit: u32::MAX,
        },
    )
}

fn set_meta(database: &Database, key: MetaKey, value: u64) {
    let write = database.begin_write().unwrap();
    write
        .open_table(META)
        .unwrap()
        .insert(key.name(), value)
        .unwrap();
    write.commit().unwrap();
}

#[test]
fn initialize_refuses_an_existing_mailbox_and_unusable_limits() {
    let database = create(LIMITS);
    let write = database.begin_write().unwrap();
    assert_eq!(
        initialize_mailbox(&write, LIMITS),
        Err(MailboxFailure::AlreadyInitialized)
    );
    write.abort().unwrap();
    assert_eq!(run(&database, Request::Start), Ok(Reply::Limits(LIMITS)));

    let fresh = empty_database();
    let write = fresh.begin_write().unwrap();
    assert_eq!(
        initialize_mailbox(
            &write,
            MailboxLimits {
                max_unverified_inbound_records: 4,
                ..LIMITS
            }
        ),
        Err(MailboxFailure::InvalidLimits(
            MailboxLimitsError::UnverifiedExceedsInbound
        ))
    );
}

#[test]
fn a_database_without_format_one_is_refused() {
    assert_eq!(
        run(&empty_database(), Request::Start),
        Err(MailboxFailure::Corrupt(MailboxCorruption::MissingTable))
    );
    let database = create(LIMITS);
    set_meta(&database, MetaKey::Format, 2);
    assert_eq!(
        run(&database, Request::Start),
        Err(MailboxFailure::Corrupt(
            MailboxCorruption::UnsupportedFormat { found: 2 }
        ))
    );
}

#[test]
fn queued_message_is_replayed_and_settled() {
    let database = create(LIMITS);
    let message = sent(2, 1);
    assert_eq!(
        queue(&database, &message),
        Ok(Reply::Inserted(message.message(1, LxmfDelivery::Queued)))
    );
    assert_eq!(
        replay(&database, None),
        Ok(Reply::Queued(vec![message.attempt(1, 1)]))
    );
    complete(&database, 1, 1, AttemptCompletion::Delivered);
    assert_eq!(
        list(&database, EVERYTHING),
        [message.message(1, LxmfDelivery::Delivered)]
    );
    assert_eq!(replay(&database, None), Ok(Reply::Queued(Vec::new())));
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn a_start_begins_a_new_generation_for_every_queued_record() {
    let database = create(LIMITS);
    let waiting = sent(2, 1);
    let delivered = sent(3, 2);
    queue(&database, &waiting).unwrap();
    queue(&database, &delivered).unwrap();
    complete(&database, 2, 1, AttemptCompletion::Delivered);
    assert_eq!(run(&database, Request::Start), Ok(Reply::Limits(LIMITS)));
    complete(&database, 1, 1, AttemptCompletion::Delivered);
    assert_eq!(
        replay(&database, None),
        Ok(Reply::Queued(vec![waiting.attempt(1, 2)]))
    );
    complete(&database, 1, 2, AttemptCompletion::Delivered);
    assert_eq!(
        list(&database, EVERYTHING),
        [
            delivered.message(2, LxmfDelivery::Delivered),
            waiting.message(1, LxmfDelivery::Delivered),
        ]
    );
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn retry_starts_a_new_generation_and_ignores_the_old_result() {
    let database = create(LIMITS);
    let message = sent(2, 1);
    queue(&database, &message).unwrap();
    complete(
        &database,
        1,
        1,
        AttemptCompletion::Failed(DirectSendFailure::NoRoute),
    );
    assert_eq!(
        run(&database, Request::Retry(LocalRecordId::new(1))),
        Ok(Reply::Retried(RetryOutcome::Requeued))
    );
    complete(&database, 1, 1, AttemptCompletion::Delivered);
    assert_eq!(
        list(&database, EVERYTHING),
        [message.message(1, LxmfDelivery::Queued)]
    );
    assert_eq!(
        replay(&database, None),
        Ok(Reply::Queued(vec![message.attempt(1, 2)]))
    );
    complete(&database, 1, 2, AttemptCompletion::Delivered);
    assert_eq!(
        [
            run(&database, Request::Retry(LocalRecordId::new(1))),
            run(&database, Request::Retry(LocalRecordId::new(9))),
        ],
        [
            Ok(Reply::Retried(RetryOutcome::NotFailed)),
            Ok(Reply::Retried(RetryOutcome::NotFound)),
        ]
    );
    assert_eq!(
        list(&database, EVERYTHING),
        [message.message(1, LxmfDelivery::Delivered)]
    );
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn only_settled_messages_can_be_deleted_and_only_queued_ones_cancelled() {
    let database = create(LIMITS);
    let message = sent(2, 1);
    queue(&database, &message).unwrap();
    let id = LocalRecordId::new(1);
    assert_eq!(
        run(&database, Request::Delete(id)),
        Ok(Reply::Deleted(DeleteMessageOutcome::Sending))
    );
    assert_eq!(
        [
            run(&database, Request::Cancel(id)),
            run(&database, Request::Cancel(id)),
            run(&database, Request::Cancel(LocalRecordId::new(9))),
        ],
        [
            Ok(Reply::Cancelled(CancelOutcome::Cancelled)),
            Ok(Reply::Cancelled(CancelOutcome::NotQueued)),
            Ok(Reply::Cancelled(CancelOutcome::NotFound)),
        ]
    );
    complete(&database, 1, 1, AttemptCompletion::Delivered);
    assert_eq!(
        list(&database, EVERYTHING),
        [message.message(1, LxmfDelivery::Cancelled)]
    );
    assert_eq!(replay(&database, None), Ok(Reply::Queued(Vec::new())));
    assert_eq!(
        [
            run(&database, Request::Delete(id)),
            run(&database, Request::Delete(id)),
        ],
        [
            Ok(Reply::Deleted(DeleteMessageOutcome::Deleted)),
            Ok(Reply::Deleted(DeleteMessageOutcome::NotFound)),
        ]
    );
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn inbound_and_outbound_quotas_are_separate() {
    let database = create(LIMITS);
    for second in 1..=3 {
        queue(&database, &sent(2, second)).unwrap();
    }
    assert_eq!(
        queue(&database, &sent(2, 4)),
        Err(MailboxFailure::Capacity(MailboxQuota::OutboundRecords))
    );
    for second in 1..=3 {
        assert_eq!(
            receive(&database, &received(2, second), VERIFIED),
            Ok(Reply::Inbound(InboundInsert::Inserted))
        );
    }
    assert_eq!(
        receive(&database, &received(2, 4), VERIFIED),
        Err(MailboxFailure::Capacity(MailboxQuota::InboundRecords))
    );
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn unverified_messages_have_their_own_quota_and_a_verified_copy_replaces_one() {
    let database = create(LIMITS);
    let first = received(2, 1);
    let second = received(3, 2);
    assert_eq!(
        [
            receive(&database, &first, UNVERIFIED),
            receive(&database, &second, UNVERIFIED),
            receive(&database, &first, VERIFIED),
            receive(&database, &second, UNVERIFIED),
            receive(&database, &first, VERIFIED),
        ],
        [
            Ok(Reply::Inbound(InboundInsert::Inserted)),
            Err(MailboxFailure::Capacity(
                MailboxQuota::UnverifiedInboundRecords
            )),
            Ok(Reply::Inbound(InboundInsert::VerifiedReplacement)),
            Ok(Reply::Inbound(InboundInsert::Inserted)),
            Ok(Reply::Inbound(InboundInsert::Duplicate)),
        ]
    );
    assert_eq!(
        list(&database, EVERYTHING),
        [
            second.message(2, LxmfDelivery::Received(UNVERIFIED)),
            first.message(
                1,
                LxmfDelivery::Received(InboundReceipt {
                    verification: LxmfVerification::Verified,
                    ..UNVERIFIED
                })
            ),
        ]
    );
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn deleted_messages_stay_deleted_until_the_oldest_ids_are_forgotten() {
    let database = create(LIMITS);
    let samples: Vec<_> = (1..=4).map(|second| received(2, second)).collect();
    for (id, sample) in (1..).zip(&samples) {
        receive(&database, sample, VERIFIED).unwrap();
        assert_eq!(
            run(&database, Request::Delete(LocalRecordId::new(id))),
            Ok(Reply::Deleted(DeleteMessageOutcome::Deleted))
        );
        assert_eq!(validate_mailbox(&database), Ok(LIMITS));
    }
    assert_eq!(
        [
            receive(&database, &samples[1], VERIFIED),
            receive(&database, &samples[0], VERIFIED),
        ],
        [
            Ok(Reply::Inbound(InboundInsert::Duplicate)),
            Ok(Reply::Inbound(InboundInsert::Inserted)),
        ]
    );
    assert_eq!(
        list(&database, EVERYTHING),
        [samples[0].message(5, LxmfDelivery::Received(VERIFIED))]
    );
    assert_eq!(validate_mailbox(&database), Ok(LIMITS));
}

#[test]
fn prune_deletes_the_oldest_settled_records_of_one_direction() {
    let database = create(ROOMY);
    queue(&database, &sent(2, 1)).unwrap();
    complete(&database, 1, 1, AttemptCompletion::Delivered);
    queue(&database, &sent(2, 2)).unwrap();
    queue(&database, &sent(2, 3)).unwrap();
    complete(
        &database,
        3,
        1,
        AttemptCompletion::Failed(DirectSendFailure::HostRefused),
    );
    receive(&database, &received(2, 4), VERIFIED).unwrap();
    receive(&database, &received(2, 5), UNVERIFIED).unwrap();
    assert_eq!(
        [
            run(
                &database,
                Request::Prune {
                    direction: LxmfDirection::Outbound,
                    keep: 1,
                }
            ),
            run(
                &database,
                Request::Prune {
                    direction: LxmfDirection::Inbound,
                    keep: 1,
                }
            ),
            run(
                &database,
                Request::Prune {
                    direction: LxmfDirection::Inbound,
                    keep: 1,
                }
            ),
        ],
        [
            Ok(Reply::Pruned(2)),
            Ok(Reply::Pruned(1)),
            Ok(Reply::Pruned(0))
        ]
    );
    assert_eq!(ids(&list(&database, EVERYTHING)), [5, 2]);
    assert_eq!(validate_mailbox(&database), Ok(ROOMY));
}

#[test]
fn messages_list_newest_first_by_page_direction_and_peer() {
    let database = create(MailboxLimits {
        max_page_rows: 2,
        ..ROOMY
    });
    queue(&database, &sent(2, 1)).unwrap();
    receive(&database, &received(2, 2), VERIFIED).unwrap();
    queue(&database, &sent(3, 3)).unwrap();
    receive(&database, &received(3, 4), VERIFIED).unwrap();
    let query = |direction, peer: Option<u8>, before: Option<u64>, limit| MailboxQuery {
        direction,
        peer: peer.map(|seed| identity(seed).destination()),
        before: before.map(LocalRecordId::new),
        limit,
    };
    assert_eq!(
        [
            query(None, None, None, u32::MAX),
            query(None, None, Some(3), u32::MAX),
            query(Some(LxmfDirection::Inbound), None, None, u32::MAX),
            query(None, Some(3), None, u32::MAX),
            query(Some(LxmfDirection::Outbound), Some(2), None, u32::MAX),
            query(None, None, None, 1),
            query(None, None, None, 0),
        ]
        .map(|query| ids(&list(&database, query))),
        [
            vec![4, 3],
            vec![2, 1],
            vec![4, 2],
            vec![4, 3],
            vec![1],
            vec![4],
            vec![],
        ]
    );
}

#[test]
fn conversations_list_the_newest_record_per_peer() {
    let database = create(ROOMY);
    queue(&database, &sent(2, 1)).unwrap();
    receive(&database, &received(3, 2), VERIFIED).unwrap();
    receive(&database, &received(2, 3), VERIFIED).unwrap();
    queue(&database, &sent(4, 4)).unwrap();
    let conversations = |before: Option<u64>| {
        let request = Request::Conversations(ConversationQuery {
            before: before.map(LocalRecordId::new),
            limit: u32::MAX,
        });
        let Ok(Reply::Messages(messages)) = run(&database, request) else {
            panic!("conversations failed");
        };
        ids(&messages)
    };
    assert_eq!(
        [None, Some(4), Some(3)].map(conversations),
        [vec![4, 3, 2], vec![3, 2], vec![2]]
    );
}

#[test]
fn replay_pages_through_queued_records_oldest_first() {
    let database = create(LIMITS);
    let samples: Vec<_> = (1..=3).map(|second| sent(2, second)).collect();
    for sample in &samples {
        queue(&database, sample).unwrap();
    }
    assert_eq!(
        [replay(&database, None), replay(&database, Some(2))],
        [
            Ok(Reply::Queued(vec![
                samples[0].attempt(1, 1),
                samples[1].attempt(2, 1)
            ])),
            Ok(Reply::Queued(vec![samples[2].attempt(3, 1)])),
        ]
    );
}

#[test]
fn validation_finds_broken_indexes_records_and_counters() {
    let queued_index = create(LIMITS);
    queue(&queued_index, &sent(2, 1)).unwrap();
    let write = queued_index.begin_write().unwrap();
    write.open_table(QUEUED).unwrap().remove(1_u64).unwrap();
    write.commit().unwrap();

    let record = create(LIMITS);
    queue(&record, &sent(2, 1)).unwrap();
    let write = record.begin_write().unwrap();
    write
        .open_table(RECORDS)
        .unwrap()
        .insert(1_u64, [9_u8; RECORD_METADATA_BYTES].as_slice())
        .unwrap();
    write.commit().unwrap();

    let counter = create(LIMITS);
    queue(&counter, &sent(2, 1)).unwrap();
    set_meta(&counter, MetaKey::OutboundRecords, 2);

    assert_eq!(
        [
            validate_mailbox(&queued_index),
            validate_mailbox(&record),
            validate_mailbox(&counter),
        ],
        [
            Err(MailboxFailure::Corrupt(MailboxCorruption::QueuedIndex(
                LocalRecordId::new(1)
            ))),
            Err(MailboxFailure::Corrupt(MailboxCorruption::RecordMetadata(
                LocalRecordId::new(1)
            ))),
            Err(MailboxFailure::Corrupt(MailboxCorruption::Counter(
                MetaKey::OutboundRecords
            ))),
        ]
    );
}

#[test]
fn records_round_trip_through_the_binary_layout() {
    let wire = sent(2, 1).wire;
    let states = [
        RecordState::Received(VERIFIED),
        RecordState::Received(UNVERIFIED),
        RecordState::Outbound {
            generation: 1,
            state: OutboundState::Queued,
        },
        RecordState::Outbound {
            generation: 7,
            state: OutboundState::Delivered,
        },
        RecordState::Outbound {
            generation: 2,
            state: OutboundState::Failed(DirectSendFailure::DeliveryTimedOut),
        },
        RecordState::Outbound {
            generation: 3,
            state: OutboundState::Cancelled,
        },
    ];
    let id = LocalRecordId::new(1);
    for state in states {
        let record = StoredRecord {
            state,
            exact_wire: wire.clone(),
        };
        assert_eq!(StoredRecord::decode(id, &record.encode()), Ok(record));
    }
    let failed = StoredRecord {
        state: states[4],
        exact_wire: wire.clone(),
    };
    assert_eq!(
        failed.encode(),
        [&[4, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2][..], &wire].concat()
    );
    let received = StoredRecord {
        state: states[0],
        exact_wire: wire.clone(),
    };
    assert_eq!(
        received.encode(),
        [&[1, 1, 1, 0, 7, 7, 7, 7, 7, 7, 7, 7][..], &wire].concat()
    );
}

#[test]
fn malformed_records_are_refused() {
    let wire = sent(2, 1).wire;
    let id = LocalRecordId::new(4);
    let metadata = MailboxCorruption::RecordMetadata(id);
    assert_eq!(
        [
            vec![2_u8, 0, 0],
            [[2, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1].as_slice(), &wire].concat(),
            [[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].as_slice(), &wire].concat(),
            [[2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1].as_slice(), &wire].concat(),
            [[4, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1].as_slice(), &wire].concat(),
            [[1, 3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0].as_slice(), &wire].concat(),
            [[6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1].as_slice(), &wire].concat(),
            [[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1].as_slice(), &wire[..40]].concat(),
        ]
        .map(|bytes| StoredRecord::decode(id, &bytes)),
        [
            Err(metadata),
            Err(metadata),
            Err(metadata),
            Err(metadata),
            Err(metadata),
            Err(metadata),
            Err(metadata),
            Err(MailboxCorruption::RecordWire(id)),
        ]
    );
}
