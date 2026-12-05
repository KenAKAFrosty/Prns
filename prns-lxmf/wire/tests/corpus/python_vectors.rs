use prns_lxmf_wire::{
    encode_current_lxmf_announce, normalize_lxmf_display_name, parse_lxmf_announce,
    select_delivery, ticket_stamp_matches, validate_pow_stamp, AnnouncedDisplayName,
    AnnouncedStampCost, CarrierKind, DeliveryMethod, DesiredDelivery, DestinationBinding,
    LxmfMessageId, MessageView, PowBudget, Representation, RequiredStampCost, SignatureError,
    StampAdmission, StampError, StampKind, StampPolicy, StampPolicyError, StampValidation,
    StampView, WireError,
};
use sha2::{Digest, Sha256};

const MIN_REDACTION_CHECK_LEN: usize = 8;

use super::{
    array, corpus, decode, fixture, message_id, parse_bound, saturated_selection_content_size,
    BUDGET, GENERATOR, LIMITS, NEGATIVE_NAMES, POSITIVE_NAMES, REQUIREMENTS,
};

#[test]
fn corpus_provenance_and_fixture_inventory_are_closed() {
    let corpus = corpus();
    assert_eq!(
        hex::encode(Sha256::digest(GENERATOR)),
        corpus.generator_source_sha256
    );
    assert_eq!(
        hex::encode(Sha256::digest(REQUIREMENTS)),
        corpus.requirements_sha256
    );
    assert_eq!(corpus.delivery_constants.encrypted_packet_max_content, 295);
    assert_eq!(corpus.delivery_constants.link_packet_max_content, 319);
    assert_eq!(corpus.delivery_constants.pow_stamp_length, 32);
    assert_eq!(corpus.delivery_constants.ticket_length, 16);

    let mut positives: Vec<&str> = corpus
        .messages
        .iter()
        .map(|message| message.name.as_str())
        .collect();
    positives.sort_unstable();
    assert_eq!(positives, POSITIVE_NAMES);
    let mut negatives: Vec<&str> = corpus
        .negative_mutations
        .iter()
        .map(|mutation| mutation.name.as_str())
        .collect();
    negatives.sort_unstable();
    assert_eq!(negatives, NEGATIVE_NAMES);
    assert_eq!(corpus.inbound_oracles.len(), 1);
    assert_eq!(
        corpus.inbound_oracles[0].name,
        "exact_four_array16_raw_hash"
    );
}

#[test]
fn shared_announce_vectors_match_existing_consumers_and_python_projection() {
    let corpus = corpus();
    let mut names: Vec<&str> = corpus
        .announce_vectors
        .iter()
        .map(|fixture| fixture.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "browser_playground_legacy",
            "personal_hopspot_e290_legacy",
            "prns_direct_current",
            "python_display_normalization",
            "python_lxmf_current",
        ]
    );
    for fixture in &corpus.announce_vectors {
        let raw = decode(&fixture.raw_hex);
        assert!(
            ["legacy_two_item", "current_three_item"].contains(&fixture.format.as_str()),
            "{}",
            fixture.name
        );
        let parsed = parse_lxmf_announce(&raw, 255);
        let display_name = fixture
            .display_name_hex
            .as_deref()
            .map(|name| String::from_utf8(decode(name)).expect("UTF-8 fixture name"));
        let expected_name = match display_name.as_deref() {
            Some(name) => AnnouncedDisplayName::Structured(name),
            None => AnnouncedDisplayName::Absent,
        };
        let expected_cost = match fixture.python_stamp_cost {
            Some(cost) => AnnouncedStampCost::Required(cost),
            None => AnnouncedStampCost::NotRequired,
        };
        assert_eq!(
            (parsed.display_name, parsed.stamp_cost),
            (expected_name, expected_cost),
            "{}",
            fixture.name
        );
        let mut normalized = [0u8; 255];
        let projected = match parsed.display_name {
            AnnouncedDisplayName::Structured(name) => {
                Some(normalize_lxmf_display_name(name, &mut normalized).expect("normalization"))
            }
            other => panic!("{}: unexpected display name {other:?}", fixture.name),
        };
        assert_eq!(
            projected,
            fixture.python_display_name.as_deref(),
            "{}",
            fixture.name
        );
        if fixture.name == "prns_direct_current" {
            assert!(!fixture.python_compression_support);
            let mut encoded = [0u8; 64];
            let length = encode_current_lxmf_announce(b"Prns live peer", &mut encoded)
                .expect("service announce");
            assert_eq!(&encoded[..length], raw);
        }
    }
    assert_eq!(
        decode(
            &corpus
                .announce_vectors
                .iter()
                .find(|fixture| fixture.name == "personal_hopspot_e290_legacy")
                .expect("Personal Hopspot fixture")
                .raw_hex
        ),
        b"\x92\xc4\x15Personal Hopspot E290\xc0"
    );
    assert_eq!(
        decode(
            &corpus
                .announce_vectors
                .iter()
                .find(|fixture| fixture.name == "browser_playground_legacy")
                .expect("browser fixture")
                .raw_hex
        ),
        b"\x92\xc4\x17Prns Browser Playground\xc0"
    );
}

#[test]
fn all_python_positive_messages_parse_authenticate_and_select_the_same_lane() {
    let corpus = corpus();
    for expected_name in POSITIVE_NAMES {
        let fixture = fixture(&corpus, expected_name);
        let full_wire = decode(&fixture.full_wire_hex);
        let destination = array::<16>(&fixture.destination_hash_hex);
        let message = parse_bound(fixture, &full_wire, &destination).expect("positive carrier");

        assert_eq!(
            message.normalized_wire_len(),
            full_wire.len(),
            "{expected_name}"
        );
        assert_eq!(message.destination_hash(), &destination, "{expected_name}");
        assert_eq!(
            message.source_hash(),
            &array::<16>(&fixture.source_hash_hex)
        );
        assert_eq!(message.signature(), &array::<64>(&fixture.signature_hex));
        assert_eq!(message.payload().raw(), decode(&fixture.wire_payload_hex));
        assert_eq!(
            message.payload().timestamp_bits(),
            u64::from_be_bytes(array::<8>(&fixture.decoded.timestamp_f64_bits_hex,))
        );
        assert_eq!(
            message.payload().title().as_bytes(),
            decode(&fixture.decoded.title_hex)
        );
        assert_eq!(
            message.payload().content().as_bytes(),
            decode(&fixture.decoded.content_hex)
        );
        assert_eq!(
            message.payload().fields().raw(),
            decode(&fixture.fields_msgpack_hex)
        );
        assert_eq!(message.message_id(), message_id(&fixture.message_id_hex));
        assert_eq!(
            message.selection_content_size(),
            saturated_selection_content_size(fixture)
        );

        let ingress_payload = decode(&fixture.ingress.payload_hex);
        let expected_body = if fixture.ingress.carrier_event == "destination_data" {
            ingress_payload.as_slice()
        } else {
            &ingress_payload[16..]
        };
        assert_eq!(message.carrier_body(), expected_body, "{expected_name}");
        let expected_carrier = match fixture.ingress.carrier_event.as_str() {
            "destination_data" => {
                assert_eq!(
                    fixture.ingress.implied_destination_hash_hex.as_deref(),
                    Some(fixture.destination_hash_hex.as_str())
                );
                CarrierKind::Opportunistic
            }
            "link_data" => CarrierKind::LinkDataContextNone,
            "resource_complete" => CarrierKind::ResourceComplete,
            other => panic!("unexpected carrier {other}"),
        };
        assert_eq!(message.carrier_kind(), expected_carrier);
        assert_eq!(message.destination_binding(), DestinationBinding::Receiving);

        let payload4 = decode(&fixture.payload4_hex);
        assert_eq!(
            message.payload().payload_without_stamp_len(),
            payload4.len()
        );
        let mut payload_output = vec![0_u8; payload4.len()];
        assert_eq!(
            message
                .payload()
                .write_payload_without_stamp(&mut payload_output)
                .expect("payload scratch"),
            payload4.len()
        );
        assert_eq!(payload_output, payload4);
        let mut signature_input = vec![0_u8; message.signature_input_len()];
        assert_eq!(
            message
                .write_signature_input(&mut signature_input)
                .expect("signature input scratch"),
            signature_input.len()
        );
        assert!(message
            .write_signature_input(&mut signature_input[..1])
            .is_err());

        let source_public_key = array::<64>(&fixture.source_public_key_hex);
        let source = message
            .bind_source_identity(&source_public_key)
            .expect("source destination binding");
        let verified = message.verify_signature(&source).expect("Python signature");
        let validated = match &fixture.stamp {
            None => verified
                .apply_stamp_policy(StampPolicy::NotRequired)
                .expect("explicit unstamped policy"),
            Some(stamp) if stamp.kind == "ticket" => {
                let ticket = array::<16>(stamp.ticket_hex.as_deref().expect("ticket fixture"));
                verified
                    .apply_stamp_policy(StampPolicy::IssuedTickets(&[ticket]))
                    .expect("issued ticket")
            }
            Some(stamp) if stamp.kind == "proof_of_work" => {
                let target_cost = RequiredStampCost::new(stamp.target_cost.expect("PoW cost"))
                    .expect("policy cost");
                verified
                    .apply_stamp_policy(StampPolicy::ProofOfWork {
                        target_cost,
                        budget: BUDGET,
                    })
                    .expect("Python PoW")
            }
            Some(stamp) => panic!("unexpected stamp kind {}", stamp.kind),
        };
        assert_eq!(validated.message().message_id(), message.message_id());
        match (&fixture.stamp, validated.stamp_admission()) {
            (None, StampAdmission::NotRequired) => {}
            (Some(stamp), StampAdmission::IssuedTicket) if stamp.kind == "ticket" => {
                assert_eq!(stamp.value, 256);
                assert_eq!(
                    message.payload().stamp(),
                    Some(StampView::Ticket(&array::<16>(&stamp.hex)))
                );
            }
            (Some(stamp), StampAdmission::ProofOfWork { target_cost, value })
                if stamp.kind == "proof_of_work" =>
            {
                assert_eq!(target_cost.get(), stamp.target_cost.expect("cost"));
                assert_eq!(value, stamp.value);
                assert_eq!(
                    message.payload().stamp(),
                    Some(StampView::ProofOfWork(&array::<32>(&stamp.hex)))
                );
            }
            other => panic!("unexpected admission {other:?}"),
        }

        let desired = if fixture.desired_method == "opportunistic" {
            DesiredDelivery::Opportunistic
        } else {
            DesiredDelivery::Direct
        };
        let decision = select_delivery(desired, saturated_selection_content_size(fixture));
        assert_eq!(
            decision.method,
            if fixture.actual_method == "opportunistic" {
                DeliveryMethod::Opportunistic
            } else {
                DeliveryMethod::Direct
            }
        );
        assert_eq!(
            decision.representation,
            if fixture.representation == "packet" {
                Representation::Packet
            } else {
                Representation::Resource
            }
        );

        let debug = format!("{message:?}");
        for secret in [fixture.title_for_debug(), fixture.content_for_debug()] {
            if secret.len() >= MIN_REDACTION_CHECK_LEN {
                assert!(!debug.contains(&secret));
            }
        }
        assert!(!debug.contains(&fixture.signature_hex));
    }
}

#[test]
fn current_message_ticket_field_never_self_authorizes() {
    let corpus = corpus();
    let fixture = fixture(&corpus, "ticket_stamp_16");
    let full_wire = decode(&fixture.full_wire_hex);
    let destination = array::<16>(&fixture.destination_hash_hex);
    let message = parse_bound(fixture, &full_wire, &destination).expect("ticket carrier");
    assert_eq!(
        message.payload().fields().raw(),
        decode(&fixture.fields_msgpack_hex)
    );
    let fields = message.payload().fields().raw();
    let carried_ticket = array::<16>(
        fixture
            .stamp
            .as_ref()
            .and_then(|stamp| stamp.ticket_hex.as_deref())
            .expect("carried FIELD_TICKET"),
    );
    assert_eq!(&fields[..3], &[0x81, 0x0c, 0x92]);
    assert_eq!(&fields[12..14], &[0xc4, 0x10]);
    assert_eq!(&fields[14..], &carried_ticket);

    let public_key = array::<64>(&fixture.source_public_key_hex);
    let source = message
        .bind_source_identity(&public_key)
        .expect("source destination binding");
    let verified = message.verify_signature(&source).expect("Python signature");
    let no_issued_tickets: [[u8; 16]; 0] = [];

    assert_eq!(
        verified
            .apply_stamp_policy(StampPolicy::IssuedTickets(&no_issued_tickets))
            .unwrap_err(),
        StampPolicyError::Rejected {
            kind: StampKind::Ticket
        }
    );
    assert_eq!(
        verified
            .apply_stamp_policy(StampPolicy::IssuedTicketsOrProofOfWork {
                tickets: &no_issued_tickets,
                target_cost: RequiredStampCost::new(1).expect("valid cost"),
                budget: BUDGET,
            })
            .unwrap_err(),
        StampPolicyError::Rejected {
            kind: StampKind::Ticket
        }
    );
}

#[test]
fn stamp_helpers_check_their_budget_and_report_the_digest_value() {
    let message_id = LxmfMessageId::new([0_u8; 32]);
    let pow_stamp = [0_u8; 32];
    let lowest = RequiredStampCost::new(RequiredStampCost::MIN).expect("lowest cost");
    let highest = RequiredStampCost::new(RequiredStampCost::MAX).expect("highest cost");

    assert_eq!(
        validate_pow_stamp(
            &pow_stamp,
            &message_id,
            lowest,
            PowBudget {
                max_expand_rounds: 2_999
            }
        ),
        Err(StampError::BudgetExceeded {
            required: 3_000,
            authorized: 2_999,
        })
    );
    let at_lowest = validate_pow_stamp(&pow_stamp, &message_id, lowest, BUDGET).expect("cost 1");
    let at_highest =
        validate_pow_stamp(&pow_stamp, &message_id, highest, BUDGET).expect("cost 254");
    let value = match at_lowest {
        StampValidation::MeetsCost { value } | StampValidation::BelowCost { value } => value,
    };
    let expected_at_lowest = if value >= 1 {
        StampValidation::MeetsCost { value }
    } else {
        StampValidation::BelowCost { value }
    };
    assert_eq!(
        (at_lowest, at_highest),
        (expected_at_lowest, StampValidation::BelowCost { value })
    );
    assert!(!ticket_stamp_matches(&[0_u8; 16], &message_id, &[0_u8; 16]));
}

#[test]
fn every_negative_mutation_preserves_its_expected_failure_class() {
    let corpus = corpus();
    for expected_name in NEGATIVE_NAMES {
        let mutation = corpus
            .negative_mutations
            .iter()
            .find(|entry| entry.name == expected_name)
            .expect("negative fixture");
        let based_on = fixture(&corpus, &mutation.based_on);
        let wire = decode(&mutation.full_wire_hex);

        if mutation.python_parse.result == "exception" {
            assert_eq!(
                mutation.python_parse.exception_type.as_deref(),
                Some("InsufficientDataException")
            );
            assert!(MessageView::parse_complete(&wire, LIMITS).is_err());
            continue;
        }

        let message = MessageView::parse_complete(&wire, LIMITS).expect("structural negative");
        assert_eq!(
            message.message_id(),
            message_id(
                mutation
                    .python_parse
                    .message_id_hex
                    .as_deref()
                    .expect("message id")
            )
        );
        let source_public_key = array::<64>(&based_on.source_public_key_hex);
        match mutation.name.as_str() {
            "source_hash_bit_flip" => {
                assert_eq!(
                    mutation.python_parse.unverified_reason.as_deref(),
                    Some("source_unknown")
                );
                assert_eq!(
                    message
                        .bind_source_identity(&source_public_key)
                        .unwrap_err(),
                    SignatureError::SourceHashMismatch
                );
            }
            "signature_bit_flip" | "content_bit_flip" => {
                assert_eq!(mutation.python_parse.signature_validated, Some(false));
                let source = message
                    .bind_source_identity(&source_public_key)
                    .expect("bound source");
                assert!(matches!(
                    message.verify_signature(&source),
                    Err(SignatureError::InvalidSignature
                        | SignatureError::InvalidSignaturePoint
                        | SignatureError::NonPrimeOrderSignaturePoint)
                ));
            }
            "pow_stamp_bit_flip" | "ticket_stamp_bit_flip" => {
                assert_eq!(mutation.python_parse.signature_validated, Some(true));
                let destination = array::<16>(&based_on.destination_hash_hex);
                let bound =
                    parse_bound(based_on, &wire, &destination).expect("bound stamp mutation");
                let source = bound
                    .bind_source_identity(&source_public_key)
                    .expect("bound source");
                let verified = bound
                    .verify_signature(&source)
                    .expect("stamp excluded from signature");
                let expected_stamp = mutation
                    .stamp_validation
                    .as_ref()
                    .expect("stamp validation");
                assert!(!expected_stamp.valid);
                let error = if expected_stamp.kind == "ticket" {
                    let ticket =
                        array::<16>(expected_stamp.ticket_hex.as_deref().expect("issued ticket"));
                    verified.apply_stamp_policy(StampPolicy::IssuedTickets(&[ticket]))
                } else {
                    verified.apply_stamp_policy(StampPolicy::ProofOfWork {
                        target_cost: RequiredStampCost::new(
                            expected_stamp.target_cost.expect("PoW cost"),
                        )
                        .expect("policy cost"),
                        budget: BUDGET,
                    })
                }
                .expect_err("mutated stamp must fail");
                assert_eq!(
                    error,
                    StampPolicyError::Rejected {
                        kind: if expected_stamp.kind == "ticket" {
                            StampKind::Ticket
                        } else {
                            StampKind::ProofOfWork
                        }
                    }
                );
            }
            other => panic!("unhandled negative fixture {other}"),
        }
    }
}

#[test]
fn exact_four_raw_and_stamped_canonicalization_rules_are_distinct() {
    let corpus = corpus();
    let basic = fixture(&corpus, "basic_binary");
    let oracle = &corpus.inbound_oracles[0];
    assert_eq!(oracle.name, "exact_four_array16_raw_hash");
    assert_ne!(oracle.received_payload_hex, oracle.canonical_repack_hex);
    let public_key = array::<64>(&oracle.source_public_key_hex);

    let array16_wire = decode(&oracle.full_wire_hex);
    let raw4 = MessageView::parse_complete(&array16_wire, LIMITS).expect("array16 exact-four");
    assert_eq!(raw4.payload().raw(), decode(&oracle.received_payload_hex));
    assert_eq!(raw4.message_id(), message_id(&oracle.message_id_hex));
    let source = raw4
        .bind_source_identity(&public_key)
        .expect("source binding");
    raw4.verify_signature(&source)
        .expect("Python-signed raw array16 payload");

    let basic_wire = decode(&basic.full_wire_hex);
    let basic_payload = decode(&basic.wire_payload_hex);
    let mut stamped_array16 = basic_wire[..96].to_vec();
    stamped_array16.extend_from_slice(&[0xdc, 0x00, 0x05]);
    stamped_array16.extend_from_slice(&basic_payload[1..]);
    stamped_array16.extend_from_slice(&[0xc4, 0x10]);
    stamped_array16.extend_from_slice(&[0_u8; 16]);
    let stamped = MessageView::parse_complete(&stamped_array16, LIMITS)
        .expect("outer array width excluded from stamped canonical payload");
    assert_eq!(stamped.message_id(), message_id(&basic.message_id_hex));
    let source = stamped
        .bind_source_identity(&public_key)
        .expect("source binding");
    stamped
        .verify_signature(&source)
        .expect("canonical first four retain signature");

    let noncanonical_tail = decode(
        "95cb41d954fc40000000c500094772656574696e6773c41648656c6c6f2066726f6d20507974686f6e204c584d4680c41000000000000000000000000000000000",
    );
    let mut noncanonical_stamped = basic_wire[..96].to_vec();
    noncanonical_stamped.extend_from_slice(&noncanonical_tail);
    assert_eq!(
        MessageView::parse_complete(&noncanonical_stamped, LIMITS).unwrap_err(),
        WireError::NonCanonicalStampedPayload
    );

    let mut array32_raw4 = array16_wire[..96].to_vec();
    array32_raw4.extend_from_slice(&[0xdd, 0, 0, 0, 4]);
    array32_raw4.extend_from_slice(&array16_wire[99..]);
    MessageView::parse_complete(&array32_raw4, LIMITS).expect("array32 exact-four parser");
}
