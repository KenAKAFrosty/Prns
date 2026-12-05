use prns_lxmf_wire::{
    validate_messagepack_value, BytesEncoding, Canonicality, CarrierIngress, DestinationBinding,
    LimitKind, MessagePackKind, MessageView, RequiredStampCost, StampAdmission, StampPolicy,
    StampPolicyError, StampView, WireError, WireErrorKind, WireLimits, ABSOLUTE_MAX_NESTING_DEPTH,
};

use super::{array, corpus, decode, fixture, message_id, BUDGET, LIMITS};

const BASIC_TIMESTAMP: &[u8] = &[0xcb, 0x41, 0xd9, 0x54, 0xfc, 0x40, 0x00, 0x00, 0x00];
const BASIC_TITLE: &[u8] = b"\xc4\x09Greetings";
const BASIC_CONTENT: &[u8] = b"\xc4\x16Hello from Python LXMF";
const EMPTY_MAP: &[u8] = &[0x80];

/// A message with an arbitrary header and the given payload, for structural checks.
fn wire_with_payload(payload: &[u8]) -> Vec<u8> {
    let mut wire = vec![0x5a; 96];
    wire.extend_from_slice(payload);
    wire
}

fn payload(items: &[&[u8]]) -> Vec<u8> {
    let count = u8::try_from(items.len()).expect("fixarray item count");
    let mut payload = vec![0x90 | count];
    for item in items {
        payload.extend_from_slice(item);
    }
    payload
}

/// Every deliberate difference from Python LXMF listed in PROVENANCE.md is refused with its own error.
#[test]
fn each_documented_deviation_is_refused_with_its_own_error() {
    let integer_timestamp: &[u8] = &[0xce, 0x65, 0x53, 0xf1, 0x00];
    let cases: [(&str, Vec<u8>, WireError, WireErrorKind); 9] = [
        (
            "integer timestamp",
            payload(&[integer_timestamp, BASIC_TITLE, BASIC_CONTENT, EMPTY_MAP]),
            WireError::InvalidTimestamp { marker: 0xce },
            WireErrorKind::Timestamp,
        ),
        (
            "nil title",
            payload(&[BASIC_TIMESTAMP, &[0xc0], BASIC_CONTENT, EMPTY_MAP]),
            WireError::InvalidTitle { marker: 0xc0 },
            WireErrorKind::TitleOrContent,
        ),
        (
            "integer content",
            payload(&[BASIC_TIMESTAMP, BASIC_TITLE, &[0x07], EMPTY_MAP]),
            WireError::InvalidContent { marker: 0x07 },
            WireErrorKind::TitleOrContent,
        ),
        (
            "array fields",
            payload(&[BASIC_TIMESTAMP, BASIC_TITLE, BASIC_CONTENT, &[0x90]]),
            WireError::InvalidFields { marker: 0x90 },
            WireErrorKind::Fields,
        ),
        (
            "map payload",
            vec![0x80],
            WireError::PayloadNotArray { marker: 0x80 },
            WireErrorKind::PayloadShape,
        ),
        (
            "three items",
            payload(&[BASIC_TIMESTAMP, BASIC_TITLE, BASIC_CONTENT]),
            WireError::TooFewPayloadItems { count: 3 },
            WireErrorKind::PayloadShape,
        ),
        (
            "float map key",
            payload(&[
                BASIC_TIMESTAMP,
                BASIC_TITLE,
                BASIC_CONTENT,
                &[0x81, 0xca, 0, 0, 0, 0, 0xc0],
            ]),
            WireError::UnsupportedMapKey { offset: 46 },
            WireErrorKind::MapKey,
        ),
        (
            "timestamp extension in fields",
            payload(&[
                BASIC_TIMESTAMP,
                BASIC_TITLE,
                BASIC_CONTENT,
                &[0x81, 0x01, 0xd6, 0xff, 0, 0, 0, 0],
            ]),
            WireError::UnsupportedTimestampExtension { offset: 47 },
            WireErrorKind::TimestampExtension,
        ),
        (
            "trailing byte",
            [
                payload(&[BASIC_TIMESTAMP, BASIC_TITLE, BASIC_CONTENT, EMPTY_MAP]),
                vec![0x00],
            ]
            .concat(),
            WireError::TrailingBytes {
                offset: 46,
                trailing: 1,
            },
            WireErrorKind::TrailingBytes,
        ),
    ];
    for (name, payload, expected, kind) in cases {
        let wire = wire_with_payload(&payload);
        let error = MessageView::parse_complete(&wire, LIMITS).expect_err(name);
        assert_eq!((error, error.kind()), (expected, kind), "{name}");
    }
}

#[test]
fn string_title_and_content_are_accepted_like_python() {
    let wire = wire_with_payload(&payload(&[
        BASIC_TIMESTAMP,
        b"\xa9Greetings",
        b"\xa2hi",
        EMPTY_MAP,
    ]));
    let message = MessageView::parse_complete(&wire, LIMITS).expect("string title and content");
    let payload = message.payload();
    assert_eq!(
        (
            payload.title().as_bytes(),
            payload.title().encoding(),
            payload.content().as_bytes(),
            payload.content().encoding(),
        ),
        (
            &b"Greetings"[..],
            BytesEncoding::String,
            &b"hi"[..],
            BytesEncoding::String
        )
    );
}

/// Python keeps item 4 as the stamp, drops later items and hashes the
/// repacked first four, so a sixth item changes neither the ID nor the signature.
#[test]
fn items_after_the_stamp_are_ignored_like_python() {
    let corpus = corpus();
    let basic = fixture(&corpus, "basic_binary");
    let basic_wire = decode(&basic.full_wire_hex);
    let basic_payload = decode(&basic.wire_payload_hex);
    let mut six_items = basic_wire[..96].to_vec();
    six_items.push(0x96);
    six_items.extend_from_slice(&basic_payload[1..]);
    six_items.extend_from_slice(&[0xc0, 0xa5, b'l', b'a', b't', b'e', b'r']);

    let destination = array::<16>(&basic.destination_hash_hex);
    let message = MessageView::parse_ingress(
        CarrierIngress::LinkDataContextNone {
            expected_destination: &destination,
            payload: &six_items,
        },
        LIMITS,
    )
    .expect("six items");
    assert_eq!(message.message_id(), message_id(&basic.message_id_hex));
    let public_key = array::<64>(&basic.source_public_key_hex);
    let source = message
        .bind_source_identity(&public_key)
        .expect("source binding");
    let verified = message
        .verify_signature(&source)
        .expect("the signature covers only the first four items");

    let Some(StampView::Unrecognized(stamp)) = message.payload().stamp() else {
        panic!("nil stamp is unrecognized");
    };
    assert_eq!(stamp.kind(), MessagePackKind::Nil);
    assert_eq!(
        verified
            .apply_stamp_policy(StampPolicy::NotRequired)
            .map(|validated| validated.stamp_admission()),
        Ok(StampAdmission::NotRequiredStampIgnored)
    );
    assert_eq!(
        verified
            .apply_stamp_policy(StampPolicy::ProofOfWork {
                target_cost: RequiredStampCost::new(8).expect("cost"),
                budget: BUDGET,
            })
            .map(|validated| validated.stamp_admission()),
        Err(StampPolicyError::UnrecognizedStamp)
    );
}

#[test]
fn malformed_trailing_destination_and_all_limit_classes_fail_closed() {
    let corpus = corpus();
    let basic = fixture(&corpus, "basic_binary");
    let rich = fixture(&corpus, "rich_fields");
    let basic_wire = decode(&basic.full_wire_hex);
    let rich_wire = decode(&rich.full_wire_hex);

    let mut trailing = basic_wire.clone();
    trailing.push(0);
    assert!(matches!(
        MessageView::parse_complete(&trailing, LIMITS),
        Err(WireError::TrailingBytes { trailing: 1, .. })
    ));
    let mut reserved = basic_wire.clone();
    reserved[97] = 0xc1;
    assert!(matches!(
        MessageView::parse_complete(&reserved, LIMITS),
        Err(WireError::ReservedMarker { .. })
    ));

    let destination = array::<16>(&basic.destination_hash_hex);
    let mut wrong_destination = destination;
    wrong_destination[0] ^= 1;
    let mut malformed_wrong_destination = basic_wire.clone();
    malformed_wrong_destination[97] = 0xc1;
    assert_eq!(
        MessageView::parse_ingress(
            CarrierIngress::LinkDataContextNone {
                expected_destination: &wrong_destination,
                payload: &malformed_wrong_destination,
            },
            LIMITS,
        )
        .unwrap_err(),
        WireError::DestinationMismatch
    );

    let limit_cases = [
        (
            WireLimits {
                max_wire_bytes: basic_wire.len() - 1,
                ..LIMITS
            },
            LimitKind::WireBytes,
            &basic_wire,
        ),
        (
            WireLimits {
                max_value_bytes: 8,
                ..LIMITS
            },
            LimitKind::ValueBytes,
            &basic_wire,
        ),
        (
            WireLimits {
                max_container_items: 4,
                ..LIMITS
            },
            LimitKind::ContainerItems,
            &rich_wire,
        ),
        (
            WireLimits {
                max_total_values: 4,
                ..LIMITS
            },
            LimitKind::TotalValues,
            &basic_wire,
        ),
        (
            WireLimits {
                max_scan_steps: 5,
                ..LIMITS
            },
            LimitKind::ScanSteps,
            &rich_wire,
        ),
        (
            WireLimits {
                max_nesting_depth: 2,
                ..LIMITS
            },
            LimitKind::NestingDepth,
            &rich_wire,
        ),
    ];
    for (wire_limits, expected_kind, wire) in limit_cases {
        assert!(matches!(
            MessageView::parse_complete(wire, wire_limits),
            Err(WireError::LimitExceeded { kind, .. }) if kind == expected_kind
        ));
    }

    let mut nested = vec![0x91; ABSOLUTE_MAX_NESTING_DEPTH + 1];
    nested.push(0xc0);
    let high_caller_limit = WireLimits {
        max_wire_bytes: nested.len(),
        max_value_bytes: nested.len(),
        max_container_items: 2,
        max_total_values: nested.len() + 1,
        max_scan_steps: nested.len() + 1,
        max_nesting_depth: usize::MAX,
    };
    assert!(matches!(
        validate_messagepack_value(&nested, high_caller_limit),
        Err(WireError::LimitExceeded {
            kind: LimitKind::NestingDepth,
            maximum: ABSOLUTE_MAX_NESTING_DEPTH,
            ..
        })
    ));
}

#[test]
fn scanner_covers_extensions_utf8_and_python_map_semantics() {
    let generous = WireLimits {
        max_wire_bytes: 70_000,
        max_value_bytes: 70_000,
        max_container_items: 256,
        max_total_values: 1_024,
        max_scan_steps: 8_192,
        max_nesting_depth: 16,
    };
    for encoded in [
        vec![0xd4, 0x01, 0xaa],
        vec![0xd5, 0x01, 0xaa, 0xbb],
        vec![0xd6, 0x01, 0, 1, 2, 3],
        vec![0xd7, 0x01, 0, 1, 2, 3, 4, 5, 6, 7],
        {
            let mut value = vec![0xd8, 0x01];
            value.extend_from_slice(&[0_u8; 16]);
            value
        },
        vec![0xc7, 0x00, 0x01],
        vec![0xc7, 0x03, 0x01, 1, 2, 3],
        {
            let mut value = vec![0xc8, 0x01, 0x00, 0x01];
            value.extend_from_slice(&[0_u8; 256]);
            value
        },
        {
            let mut value = vec![0xc9, 0x00, 0x01, 0x00, 0x00, 0x01];
            value.extend_from_slice(&vec![0_u8; 65_536]);
            value
        },
    ] {
        let view = validate_messagepack_value(&encoded, generous).expect("generic extension");
        assert_eq!(view.kind(), MessagePackKind::Extension);
        assert_eq!(view.canonicality(), Canonicality::Canonical);
    }

    assert!(matches!(
        validate_messagepack_value(&[0xa1, 0xff], generous),
        Err(WireError::InvalidUtf8 { .. })
    ));
    assert!(matches!(
        validate_messagepack_value(&[0x82, 0x01, 0xc0, 0xcc, 0x01, 0xc0], generous),
        Err(WireError::DuplicateMapKey { .. })
    ));
    assert!(matches!(
        validate_messagepack_value(&[0x81, 0x90, 0xc0], generous),
        Err(WireError::UnsupportedMapKey { .. })
    ));
    let mut float_key = vec![0x81, 0xcb];
    float_key.extend_from_slice(&0_f64.to_bits().to_be_bytes());
    float_key.push(0xc0);
    assert!(matches!(
        validate_messagepack_value(&float_key, generous),
        Err(WireError::UnsupportedMapKey { .. })
    ));
    assert!(matches!(
        validate_messagepack_value(&[0x81, 0x80, 0xc0], generous),
        Err(WireError::UnsupportedMapKey { .. })
    ));
    assert!(matches!(
        validate_messagepack_value(&[0x82, 0xc3, 0xc0, 0x01, 0xc0], generous),
        Err(WireError::DuplicateMapKey { .. })
    ));
    assert!(matches!(
        validate_messagepack_value(
            &[0x82, 0xd4, 0x01, 0xaa, 0xc0, 0xd4, 0x01, 0xaa, 0xc0],
            generous,
        ),
        Err(WireError::DuplicateMapKey { .. })
    ));
    assert!(matches!(
        validate_messagepack_value(&[0xd6, 0xff, 0, 0, 0, 0], generous),
        Err(WireError::UnsupportedTimestampExtension { .. })
    ));

    let tiny = WireLimits {
        max_wire_bytes: 8,
        max_value_bytes: 8,
        max_container_items: 8,
        max_total_values: 8,
        max_scan_steps: 8,
        max_nesting_depth: 4,
    };
    assert!(matches!(
        validate_messagepack_value(&[0xdb, 0xff, 0xff, 0xff, 0xff], tiny),
        Err(WireError::LimitExceeded {
            kind: LimitKind::ValueBytes,
            ..
        })
    ));
    assert!(matches!(
        validate_messagepack_value(&[0xdf, 0xff, 0xff, 0xff, 0xff], tiny),
        Err(WireError::LimitExceeded {
            kind: LimitKind::ContainerItems,
            ..
        })
    ));

    for bits in [
        0_u64,
        (-0.0_f64).to_bits(),
        f64::INFINITY.to_bits(),
        0x7ff8_0000_0000_0042,
    ] {
        let mut encoded = vec![0xcb];
        encoded.extend_from_slice(&bits.to_be_bytes());
        assert_eq!(
            validate_messagepack_value(&encoded, generous)
                .expect("float64 fixed point")
                .canonicality(),
            Canonicality::Canonical
        );
    }
}

#[test]
fn policy_ranges_and_unchecked_destinations_are_explicit() {
    assert!(RequiredStampCost::new(0).is_err());
    assert!(RequiredStampCost::new(1).is_ok());
    assert!(RequiredStampCost::new(254).is_ok());
    assert!(RequiredStampCost::new(255).is_err());

    let corpus = corpus();
    let basic = fixture(&corpus, "basic_binary");
    let wire = decode(&basic.full_wire_hex);
    let message = MessageView::parse_complete(&wire, LIMITS).expect("generic complete");
    assert_eq!(message.destination_binding(), DestinationBinding::Unchecked);
    let public_key = array::<64>(&basic.source_public_key_hex);
    let source = message
        .bind_source_identity(&public_key)
        .expect("source binding");
    let verified = message.verify_signature(&source).expect("signature");
    assert_eq!(
        verified
            .apply_stamp_policy(StampPolicy::NotRequired)
            .unwrap_err(),
        StampPolicyError::DestinationUnchecked
    );
}

#[test]
fn a_stamp_that_is_not_16_or_32_bytes_of_binary_is_unrecognized() {
    let mut odd_stamp = vec![0xc4, 20];
    odd_stamp.extend_from_slice(&[0x11; 20]);
    let wire = wire_with_payload(&payload(&[
        BASIC_TIMESTAMP,
        BASIC_TITLE,
        BASIC_CONTENT,
        EMPTY_MAP,
        &odd_stamp,
    ]));
    let message = MessageView::parse_complete(&wire, LIMITS).expect("any stamp value parses");
    let Some(StampView::Unrecognized(stamp)) = message.payload().stamp() else {
        panic!("a 20-byte stamp is unrecognized");
    };
    assert_eq!(
        (stamp.kind(), stamp.raw()),
        (MessagePackKind::Binary, &odd_stamp[..])
    );
}
