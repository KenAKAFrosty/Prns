#![no_main]

use libfuzzer_sys::fuzz_target;
use prns_lxmf_wire::{validate_messagepack_value, WireLimits};

const LIMITS: WireLimits = WireLimits {
    max_wire_bytes: 65_536,
    max_value_bytes: 65_536,
    max_container_items: 1_024,
    max_total_values: 4_096,
    max_scan_steps: 262_144,
    max_nesting_depth: 32,
};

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
    let _ = validate_messagepack_value(data, LIMITS);
    if let Some(decoded) = decode_hex(data) {
        let _ = validate_messagepack_value(&decoded, LIMITS);
    }
});
