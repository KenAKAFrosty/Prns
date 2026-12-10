use super::*;
use prns_groups_service::{
    ClockInterval, ClockReading, Descriptor, GroupService, Incoming, NamespaceId, Publication,
    PublicationValidity, RecordId, SchemaId,
};

fn clock(now: u64) -> ClockReading {
    ClockReading::Trusted(ClockInterval::new(Timestamp(now), Timestamp(now)).unwrap())
}

fn with_service<T>(
    device: &mut Device<'_>,
    group: GroupId,
    action: impl FnOnce(&mut GroupService<RedbBackend<'_>>) -> T,
) -> T {
    let catalog = device.engine.read().unwrap();
    let entry = Enrollment::find(&catalog, group.0).unwrap();
    device
        .engine
        .owned_adapter(&mut device.owner, &entry, None, |adapter, snapshot| {
            let current = snapshot.current.clone().unwrap();
            let readers = current
                .manifest
                .members
                .iter()
                .map(|member| member.endpoint().unwrap())
                .collect::<Vec<_>>();
            let mut service = GroupService::new_managed(
                adapter,
                Descriptor {
                    group,
                    control: current.control().unwrap(),
                    readers: &readers,
                },
                entry.profile.service_limits().unwrap(),
            )
            .unwrap();
            Ok(action(&mut service))
        })
        .unwrap()
}

fn next(service: &GroupService<RedbBackend<'_>>, incarnation: StoreIncarnation) -> OperationId {
    OperationTicket::new(incarnation, service.coordinator().head().unwrap().0 + 1)
        .unwrap()
        .operation_id()
}

fn publish(
    device: &mut Device<'_>,
    group: GroupId,
    record_number: u8,
    deadline: u64,
) -> (RecordId, Vec<u8>) {
    let cfg = device.descriptor(group);
    let local = cfg.identity.binding().endpoint;
    let targets = cfg
        .readers
        .iter()
        .copied()
        .filter(|target| target.id.0 != local)
        .collect::<Vec<_>>();
    with_service(device, group, |service| {
        let operation = next(service, cfg.incarnation);
        let result = service
            .publish(
                operation,
                &Publication {
                    nonce: [record_number; 32],
                    namespace: NamespaceId(17),
                    schema: SchemaId(1),
                    validity: PublicationValidity::new(
                        Timestamp(NOW),
                        Timestamp(deadline),
                        profile::service_limits().maximum_window,
                    )
                    .unwrap(),
                    targets: &targets,
                    body: b"generic record before joining",
                },
                clock(NOW),
            )
            .unwrap();
        (
            result.record,
            service.outgoing(operation).unwrap().unwrap().to_vec(),
        )
    })
}

fn receive(device: &mut Device<'_>, group: GroupId, wire: &[u8]) -> Incoming {
    let cfg = device.descriptor(group);
    with_service(device, group, |service| {
        service
            .receive(next(service, cfg.incarnation), wire, clock(NOW))
            .unwrap()
    })
}

fn join(owner: &mut Device<'_>, member: &mut Device<'_>, group: GroupId, request_number: u8) {
    let invitation = offer(owner, member, group, request_number);
    member
        .engine
        .respond(
            &mut member.owner,
            request(request_number + 1),
            invitation,
            true,
            NOW,
        )
        .unwrap();
    let work = member.work("join");
    let response = owner.receive(member.identity, &work, NOW);
    member.complete(&work, &response, NOW);
    let work = member.work("joined");
    let response = owner.receive(member.identity, &work, NOW);
    member.complete(&work, &response, NOW);
}

#[test]
fn an_add_keeps_the_era_so_pending_records_still_deliver_and_retry() {
    let directory = tempfile::tempdir().unwrap();
    let paths = ["owner", "member", "joining"].map(|name| directory.path().join(name));
    let dbs = paths.each_ref().map(|path| Database::create(path).unwrap());
    let (mut a, mut b, mut c) = (
        Device::new(&dbs[0], 1),
        Device::new(&dbs[1], 2),
        Device::new(&dbs[2], 3),
    );
    let group = a
        .engine
        .create(&mut a.owner, request(1), "safe add", NOW)
        .unwrap();
    join(&mut a, &mut b, group, 2);
    let (record, wire) = publish(&mut a, group, 31, NOW + 600);
    let (late, late_wire) = publish(&mut b, group, 32, NOW + 600);
    let before = a.descriptor(group).control;
    join(&mut a, &mut c, group, 4);
    let after = a.descriptor(group).control;
    assert_ne!(after.head, before.head);
    assert_eq!(after.era, before.era);
    assert_eq!(a.descriptor(group).readers.len(), 3);
    let sync = b.work("sync");
    let reply = a.receive(b.identity, &sync, NOW);
    b.complete(&sync, &reply, NOW);
    assert_eq!(b.descriptor(group).control, after);
    // Both directions decrypt in the retained prior epoch and pass admission.
    assert_eq!(receive(&mut b, group, &wire), Incoming::Record(record));
    assert_eq!(receive(&mut a, group, &late_wire), Incoming::Record(late));
    let cfg = b.descriptor(group);
    let receipt = with_service(&mut b, group, |service| {
        assert!(service.in_current_era(record).unwrap());
        let operation = next(service, cfg.incarnation);
        service.emit_receipt(operation, record).unwrap();
        service.outgoing(operation).unwrap().unwrap().to_vec()
    });
    assert_eq!(
        receive(&mut a, group, &receipt),
        Incoming::Receipt(prns_groups_core::DurableReceipt {
            group,
            record,
            target: Endpoint {
                id: EndpointId(cfg.identity.binding().endpoint),
                incarnation: EndpointIncarnation::new(cfg.identity.binding().incarnation).unwrap(),
            },
        })
    );
    with_service(&mut a, group, |service| {
        assert!(service.in_current_era(record).unwrap());
        assert!(!service.has_pending_authored_deliveries(clock(NOW)).unwrap());
    });
    with_service(&mut c, group, |service| {
        assert!(service.record(record).unwrap().is_none())
    });
}

#[test]
fn delivery_target_read_preserves_received_and_removed_with_historical_identity() {
    use crate::client::{Command, Reply as ClientReply};
    use prns_groups_core::{ReceiptStatus, RemovalStatus};
    let directory = tempfile::tempdir().unwrap();
    let adb = Database::create(directory.path().join("owner")).unwrap();
    let bdb = Database::create(directory.path().join("member")).unwrap();
    let (mut a, mut b) = (Device::new(&adb, 1), Device::new(&bdb, 2));
    let group = a
        .engine
        .create(&mut a.owner, request(1), "Target facts", NOW)
        .unwrap();
    join(&mut a, &mut b, group, 2);
    let cfg = a.descriptor(group);
    let peer = cfg.peers[0];
    let (record, wire) = publish(&mut a, group, 31, NOW + 600);
    assert_eq!(receive(&mut b, group, &wire), Incoming::Record(record));
    let bcfg = b.descriptor(group);
    let receipt = with_service(&mut b, group, |service| {
        let operation = next(service, bcfg.incarnation);
        service.emit_receipt(operation, record).unwrap();
        service.outgoing(operation).unwrap().unwrap().to_vec()
    });
    receive(&mut a, group, &receipt);
    super::management_tests::remove(&mut a, &mut b, group, 40);
    assert!(a.descriptor(group).peers.is_empty());
    let mut manager = crate::GroupManager::open_managed(&adb, a.identity).unwrap();
    let (reply, mut receiver) = tokio::sync::oneshot::channel();
    manager.execute(crate::Job {
        command: Command::DeliveryTargets {
            group,
            incarnation: cfg.incarnation,
            record,
            after: None,
            limit: crate::PageLimits {
                max_rows: 1,
                max_bytes: 4096,
            },
        },
        group: Some(group),
        control: None,
        reply,
        _input: None,
        wake: std::sync::Arc::new(tokio::sync::Notify::new()),
    });
    let ClientReply::DeliveryTargets(Some(page)) = receiver.try_recv().unwrap().unwrap() else {
        panic!("target page");
    };
    assert_eq!(
        page,
        crate::DeliveryTargetPage {
            targets: vec![crate::DeliveryTarget {
                endpoint: peer.endpoint,
                identity: Some(b.identity),
                receipt: ReceiptStatus::Received,
                removal: RemovalStatus::Removed,
            }],
            next: None
        }
    );
}
