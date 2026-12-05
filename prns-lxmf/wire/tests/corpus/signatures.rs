use curve25519_dalek::constants::{ED25519_BASEPOINT_POINT, EIGHT_TORSION};
use prns_lxmf_wire::{
    lxmf_delivery_destination_hash, select_delivery, DeliveryDecision, DeliveryMethod,
    DesiredDelivery, MessageView, Representation, SignatureError, ENCRYPTED_PACKET_MAX_CONTENT,
    LINK_PACKET_MAX_CONTENT, MAX_LINK_PACKET_WIRE_BYTES,
};

use super::{array, corpus, decode, fixture, LIMITS};

#[test]
fn delivery_threshold_constants_match_exact_boundaries() {
    assert_eq!(ENCRYPTED_PACKET_MAX_CONTENT, 295);
    assert_eq!(LINK_PACKET_MAX_CONTENT, 319);
    assert_eq!(MAX_LINK_PACKET_WIRE_BYTES, 431);
    assert_eq!(
        select_delivery(DesiredDelivery::Opportunistic, 295),
        DeliveryDecision {
            method: DeliveryMethod::Opportunistic,
            representation: Representation::Packet,
        }
    );
    assert_eq!(
        select_delivery(DesiredDelivery::Opportunistic, 296),
        DeliveryDecision {
            method: DeliveryMethod::Direct,
            representation: Representation::Packet,
        }
    );
    assert_eq!(
        select_delivery(DesiredDelivery::Direct, 320),
        DeliveryDecision {
            method: DeliveryMethod::Direct,
            representation: Representation::Resource,
        }
    );
}

#[test]
fn keys_and_signature_points_outside_the_prime_order_subgroup_are_refused() {
    let corpus = corpus();
    let basic = fixture(&corpus, "basic_binary");
    let mut weak_key_wire = decode(&basic.full_wire_hex);
    let mut weak_public_key = [0_u8; 64];
    weak_public_key[32] = 1;
    weak_key_wire[16..32].copy_from_slice(&lxmf_delivery_destination_hash(&weak_public_key));
    let weak_key_message =
        MessageView::parse_complete(&weak_key_wire, LIMITS).expect("structural weak key");
    assert_eq!(
        weak_key_message
            .bind_source_identity(&weak_public_key)
            .unwrap_err(),
        SignatureError::NonPrimeOrderPublicKey
    );

    let mut weak_r_wire = decode(&basic.full_wire_hex);
    weak_r_wire[32..64].fill(0);
    weak_r_wire[32] = 1;
    let weak_r_message =
        MessageView::parse_complete(&weak_r_wire, LIMITS).expect("structural weak R");
    let public_key = array::<64>(&basic.source_public_key_hex);
    let source = weak_r_message
        .bind_source_identity(&public_key)
        .expect("strong source key");
    assert_eq!(
        weak_r_message.verify_signature(&source).unwrap_err(),
        SignatureError::NonPrimeOrderSignaturePoint
    );

    let mixed_point = ED25519_BASEPOINT_POINT + EIGHT_TORSION[1];
    assert!(!mixed_point.is_small_order());
    assert!(!mixed_point.is_torsion_free());
    let mixed_encoding = mixed_point.compress().to_bytes();

    let mut mixed_public_key = array::<64>(&basic.source_public_key_hex);
    mixed_public_key[32..].copy_from_slice(&mixed_encoding);
    let mut mixed_key_wire = decode(&basic.full_wire_hex);
    mixed_key_wire[16..32].copy_from_slice(&lxmf_delivery_destination_hash(&mixed_public_key));
    let mixed_key_message =
        MessageView::parse_complete(&mixed_key_wire, LIMITS).expect("structural mixed key");
    assert_eq!(
        mixed_key_message
            .bind_source_identity(&mixed_public_key)
            .unwrap_err(),
        SignatureError::NonPrimeOrderPublicKey
    );

    let mut mixed_r_wire = decode(&basic.full_wire_hex);
    mixed_r_wire[32..64].copy_from_slice(&mixed_encoding);
    let mixed_r_message =
        MessageView::parse_complete(&mixed_r_wire, LIMITS).expect("structural mixed R");
    let source = mixed_r_message
        .bind_source_identity(&public_key)
        .expect("prime-order source key");
    assert_eq!(
        mixed_r_message.verify_signature(&source).unwrap_err(),
        SignatureError::NonPrimeOrderSignaturePoint
    );
}
