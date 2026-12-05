use super::*;
use crate::engine::{CommandId, PathRequestId, RequestPath};

#[test]
fn replacement_requester_does_not_wait_for_departed_interfaces_recursive_request() {
    for departure in [
        crate::routing::warmth::Departure::Forgotten,
        crate::routing::warmth::Departure::MayReturn,
    ] {
        let (mut relay, cached) = relay_holding_a_cached_route();
        let cached_before = relay.routing_table.path_row(&cached).unwrap();
        relay.set_protocol_policy(crate::engine::EngineProtocolPolicy {
            recursive_path_request_default: RecursivePathRequestDefault::Enabled,
            ..Default::default()
        });
        let old_phone = iface(0xA1);
        let new_phone = iface(0xA2);
        let radio = iface(0xB2);
        let destination = DestinationHash::new([0x44; 16]);
        let mut local_request = [0; BROADCAST_MTU];
        let _ = relay.write_commanded_path_request(
            CommandId(77),
            &RequestPath {
                destination,
                id: PathRequestId::new([0x77; 16]),
            },
            InstantMillis(500),
            &mut local_request,
        );
        for (phone, tag, now) in [(old_phone, 1u8, 1_000), (new_phone, 2u8, 2_000)] {
            if phone == new_phone {
                relay.interface_departed(old_phone, departure, InstantMillis(1_500));
                let mut duplicate = [0; BROADCAST_MTU];
                let size =
                    write_path_request_wire_packet(destination, None, &[1; 16], &mut duplicate)
                        .unwrap();
                assert_eq!(
                    relay.ingest_for_test(
                        InboundPacket {
                            arrived_at: InstantMillis(1_600),
                            source_interface: new_phone,
                            bytes: &mut duplicate[..size],
                        },
                        AttachedInterfaces::new(&[
                            routable_descriptor(new_phone),
                            routable_descriptor(radio)
                        ])
                    ),
                    IngestPacketOutcome::Ignored(IgnoreReason::Duplicate),
                    "departure does not erase replay protection"
                );
            }
            let descriptors = [routable_descriptor(phone), routable_descriptor(radio)];
            let mut request = [0; BROADCAST_MTU];
            let size = write_path_request_wire_packet(destination, None, &[tag; 16], &mut request)
                .unwrap();
            assert_eq!(relay.ingest_for_test(InboundPacket {
                arrived_at: InstantMillis(now), source_interface: phone, bytes: &mut request[..size],
            }, AttachedInterfaces::new(&descriptors)), IngestPacketOutcome::ForwardRecursivePathRequest { destination, id: [tag; 16] },
            "the old requesting interface cannot receive the pending response; it must not suppress its replacement");
        }
        assert_eq!(
            relay.routing_table.path_row(&cached).unwrap(),
            cached_before,
            "retained signed route evidence is independent of a departed requester"
        );
        assert_eq!(
            relay
                .pop_timed_out_path_request(InstantMillis(60_000))
                .unwrap()
                .command_id,
            CommandId(77),
            "local caller obligations remain accountable"
        );
        assert_eq!(
            relay.recursive_path_requests.take_requester(&destination),
            Some(new_phone)
        );
    }
}
