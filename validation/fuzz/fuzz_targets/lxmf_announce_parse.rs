#![no_main]

use libfuzzer_sys::fuzz_target;
use prns_lxmf_wire::{normalize_lxmf_display_name, parse_lxmf_announce, AnnouncedDisplayName};

const MAX_DISPLAY_NAME_BYTES: usize = 255;

fn exercise_announce(bytes: &[u8]) {
    let announce = parse_lxmf_announce(bytes, MAX_DISPLAY_NAME_BYTES);
    if let AnnouncedDisplayName::Structured(name) = announce.display_name {
        let mut output = [0_u8; MAX_DISPLAY_NAME_BYTES];
        let _ = normalize_lxmf_display_name(name, &mut output);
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
    exercise_announce(data);
    if let Some(decoded) = decode_hex(data) {
        exercise_announce(&decoded);
    }
});
