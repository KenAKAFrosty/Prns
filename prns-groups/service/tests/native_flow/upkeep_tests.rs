//! Storage reads of the upkeep a member repeats while idle: maintenance
//! planning and receipt repair, with every received record receipted and none
//! expired.
use super::*;
use prns_groups_store::{AtomicBackend, CommitOutcome, Mutation, Revision};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Counted<B> {
    inner: B,
    reads: Arc<AtomicUsize>,
}

impl<B: AtomicBackend> AtomicBackend for Counted<B> {
    type Error = B::Error;

    fn head(&mut self) -> Result<Revision, Self::Error> {
        self.inner.head()
    }
    fn read(&mut self, key: &[u8], max_bytes: usize) -> Result<Option<Vec<u8>>, Self::Error> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read(key, max_bytes)
    }
    fn commit(
        &mut self,
        expected: Revision,
        operation: OperationId,
        changes: &[Mutation],
    ) -> Result<CommitOutcome, Self::Error> {
        self.inner.commit(expected, operation, changes)
    }
    fn recover(&mut self, operation: OperationId) -> Result<RecoveryOutcome, Self::Error> {
        self.inner.recover(operation)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct UpkeepReads {
    planning: usize,
    repair: usize,
}

fn idle_upkeep_reads(records: u8) -> UpkeepReads {
    let mut outputs = mls_limits();
    outputs.max_pending_outputs = 512;
    let mut peers = Trio::enrolled_with_mls_limits([outputs; 3]);
    for limits in &mut peers.service_limits {
        limits.max_records = 128;
        limits.max_changes = 256;
    }
    for number in 0..records {
        let (record, wire) = peers.with_service(0, |service| {
            let operation = next(0, service.coordinator());
            let record = service
                .publish(
                    operation,
                    &publication(number, CHAT, &[endpoint(1)], b"idle"),
                    clock(),
                )
                .unwrap()
                .record;
            (
                record,
                service.outgoing(operation).unwrap().unwrap().to_vec(),
            )
        });
        assert_eq!(peers.receive(1, &wire), Incoming::Record(record));
        peers.receipt(1, record);
    }
    let reads = Arc::new(AtomicUsize::new(0));
    let db = Database::open(peers.directory.path().join("peer-1.redb")).unwrap();
    let mut owner = RedbStoreOwner::new(&db);
    let backend = Counted {
        inner: owner.open(STORAGE, incarnation(1), store_limits()).unwrap(),
        reads: reads.clone(),
    };
    let adapter = Adapter::new(
        Coordinator::new(backend, coordinator_limits()).unwrap(),
        peers.identity(1),
        peers.policy.clone(),
        peers.mls_limits[1],
    )
    .unwrap();
    let service = GroupService::new(
        adapter,
        Descriptor {
            group: GROUP,
            control: control(),
            readers: &peers.readers,
        },
        peers.service_limits[1],
    )
    .unwrap();
    reads.store(0, Ordering::Relaxed);
    assert!(service.maintenance_plan(clock(), 1, 4).unwrap().is_empty());
    let planning = reads.swap(0, Ordering::Relaxed);
    assert_eq!(service.owed_receipts().unwrap(), Vec::new());
    let repair = reads.load(Ordering::Relaxed);
    let deadline = Timestamp(NOW + 600);
    let expired = ClockReading::Trusted(ClockInterval::new(deadline, deadline).unwrap());
    assert_eq!(
        service
            .maintenance_plan(expired, 1, 4)
            .unwrap()
            .records()
            .len(),
        1
    );
    UpkeepReads { planning, repair }
}

#[test]
fn idle_upkeep_reads_do_not_grow_with_received_history() {
    let bounded = UpkeepReads {
        planning: 10,
        repair: 1,
    };
    assert_eq!(idle_upkeep_reads(4), bounded);
    assert_eq!(idle_upkeep_reads(32), bounded);
}
