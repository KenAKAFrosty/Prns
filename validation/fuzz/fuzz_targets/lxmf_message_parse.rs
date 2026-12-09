#![no_main]

use libfuzzer_sys::fuzz_target;
use prns_lxmf_wire::{CarrierIngress, MessageView, WireLimits, DESTINATION_HASH_LENGTH};

const LIMITS: WireLimits = WireLimits {
    max_wire_bytes: 4_096,
    max_value_bytes: 2_048,
    max_container_items: 256,
    max_total_values: 2_048,
    max_scan_steps: 65_536,
    max_nesting_depth: 16,
};
const RECEIVING_DESTINATION: [u8; DESTINATION_HASH_LENGTH] = [0x5a; DESTINATION_HASH_LENGTH];

fn exercise_view(message: MessageView<'_>) {
    let _ = message.message_id();
    let mut scratch = [0_u8; 8_192];
    let _ = message.write_signature_input(&mut scratch);
    let _ = message.payload().write_payload_without_stamp(&mut scratch);
    let _ = message.payload().stamp();
}

fn exercise_message(bytes: &[u8]) {
    if let Ok(message) = MessageView::parse_complete(bytes, LIMITS) {
        exercise_view(message);
    }
    if let Ok(message) = MessageView::parse_ingress(
        CarrierIngress::Opportunistic {
            implied_destination: &RECEIVING_DESTINATION,
            payload: bytes,
        },
        LIMITS,
    ) {
        exercise_view(message);
    }
}

fn decode_hex(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    for chunk in chunks {
        let high = (chunk[0] as char).to_digit(16)? as u8;
        let low = (chunk[1] as char).to_digit(16)? as u8;
        decoded.push((high << 4) | low);
    }
    Some(decoded)
}

fuzz_target!(|data: &[u8]| {
    exercise_message(data);
    if let Some(decoded) = decode_hex(data) {
        exercise_message(&decoded);
    }
});
