#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Rust checks against the Python LXMF 1.1.0 vectors, plus the rejections and
//! limits the vectors do not cover.

mod python_vectors;
mod rejections;
mod signatures;

use prns_lxmf_wire::{
    CarrierIngress, LxmfMessageId, MessageView, PowBudget, WireError, WireLimits,
};
use serde::Deserialize;

const CORPUS_JSON: &str = include_str!("../../interop/vectors/lxmf-1.1.0-v1.json");
const GENERATOR: &[u8] = include_bytes!("../../interop/python/generate_lxmf_1_1_0_vectors.py");
const REQUIREMENTS: &[u8] = include_bytes!("../../interop/python/requirements-lxmf-1.1.0.txt");

const POSITIVE_NAMES: [&str; 10] = [
    "basic_binary",
    "direct_limit_319",
    "direct_over_320",
    "empty_binary",
    "one_byte_content",
    "opportunistic_limit_295",
    "opportunistic_over_296",
    "pow_stamp_32",
    "rich_fields",
    "ticket_stamp_16",
];
const NEGATIVE_NAMES: [&str; 6] = [
    "content_bit_flip",
    "pow_stamp_bit_flip",
    "signature_bit_flip",
    "source_hash_bit_flip",
    "ticket_stamp_bit_flip",
    "truncated_payload",
];

const LIMITS: WireLimits = WireLimits {
    max_wire_bytes: 4_096,
    max_value_bytes: 2_048,
    max_container_items: 256,
    max_total_values: 2_048,
    max_scan_steps: 65_536,
    max_nesting_depth: 16,
};
const BUDGET: PowBudget = PowBudget {
    max_expand_rounds: 3_000,
};

#[derive(Deserialize)]
pub(crate) struct Corpus {
    generator_source_sha256: String,
    requirements_sha256: String,
    delivery_constants: DeliveryConstants,
    messages: Vec<MessageFixture>,
    negative_mutations: Vec<NegativeFixture>,
    inbound_oracles: Vec<InboundOracle>,
    announce_vectors: Vec<AnnounceFixture>,
}

#[derive(Deserialize)]
pub(crate) struct DeliveryConstants {
    encrypted_packet_max_content: usize,
    link_packet_max_content: usize,
    pow_stamp_length: usize,
    ticket_length: usize,
}

#[derive(Deserialize)]
pub(crate) struct MessageFixture {
    name: String,
    desired_method: String,
    actual_method: String,
    representation: String,
    selection_content_size: i64,
    destination_hash_hex: String,
    source_hash_hex: String,
    source_public_key_hex: String,
    signature_hex: String,
    payload4_hex: String,
    wire_payload_hex: String,
    fields_msgpack_hex: String,
    full_wire_hex: String,
    message_id_hex: String,
    decoded: DecodedFixture,
    stamp: Option<StampFixture>,
    ingress: IngressFixture,
}

#[derive(Deserialize)]
pub(crate) struct DecodedFixture {
    timestamp_f64_bits_hex: String,
    title_hex: String,
    content_hex: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StampFixture {
    kind: String,
    hex: String,
    target_cost: Option<u16>,
    ticket_hex: Option<String>,
    value: u16,
}

#[derive(Deserialize)]
pub(crate) struct IngressFixture {
    carrier_event: String,
    payload_hex: String,
    implied_destination_hash_hex: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct NegativeFixture {
    name: String,
    based_on: String,
    full_wire_hex: String,
    python_parse: PythonParse,
    stamp_validation: Option<NegativeStamp>,
}

#[derive(Deserialize)]
pub(crate) struct PythonParse {
    result: String,
    message_id_hex: Option<String>,
    signature_validated: Option<bool>,
    unverified_reason: Option<String>,
    exception_type: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct NegativeStamp {
    kind: String,
    target_cost: Option<u16>,
    ticket_hex: Option<String>,
    valid: bool,
}

#[derive(Deserialize)]
pub(crate) struct InboundOracle {
    name: String,
    full_wire_hex: String,
    received_payload_hex: String,
    canonical_repack_hex: String,
    message_id_hex: String,
    source_public_key_hex: String,
}

#[derive(Deserialize)]
pub(crate) struct AnnounceFixture {
    name: String,
    format: String,
    raw_hex: String,
    display_name_hex: Option<String>,
    python_display_name: Option<String>,
    python_stamp_cost: Option<u64>,
    python_compression_support: bool,
}

fn corpus() -> Corpus {
    serde_json::from_str(CORPUS_JSON).expect("checked-in LXMF corpus JSON")
}

fn decode(hex_value: &str) -> Vec<u8> {
    hex::decode(hex_value).expect("fixture hex")
}

fn array<const N: usize>(hex_value: &str) -> [u8; N] {
    decode(hex_value).try_into().expect("fixture fixed length")
}

fn fixture<'a>(corpus: &'a Corpus, name: &str) -> &'a MessageFixture {
    corpus
        .messages
        .iter()
        .find(|message| message.name == name)
        .expect("fixture name")
}

fn saturated_selection_content_size(fixture: &MessageFixture) -> usize {
    match fixture.selection_content_size {
        -1 => 0,
        value => usize::try_from(value).expect("nonnegative Python content size fits usize"),
    }
}

fn parse_bound<'a>(
    fixture: &MessageFixture,
    full_wire: &'a [u8],
    destination: &'a [u8; 16],
) -> Result<MessageView<'a>, WireError> {
    match (
        fixture.actual_method.as_str(),
        fixture.representation.as_str(),
    ) {
        ("opportunistic", "packet") => MessageView::parse_ingress(
            CarrierIngress::Opportunistic {
                implied_destination: destination,
                payload: &full_wire[16..],
            },
            LIMITS,
        ),
        ("direct", "packet") => MessageView::parse_ingress(
            CarrierIngress::LinkDataContextNone {
                expected_destination: destination,
                payload: full_wire,
            },
            LIMITS,
        ),
        ("direct", "resource") => MessageView::parse_ingress(
            CarrierIngress::ResourceComplete {
                expected_destination: destination,
                payload: full_wire,
            },
            LIMITS,
        ),
        lane => panic!("unexpected fixture lane {lane:?}"),
    }
}

fn message_id(hex_value: &str) -> LxmfMessageId {
    LxmfMessageId::new(array::<32>(hex_value))
}

impl MessageFixture {
    fn title_for_debug(&self) -> String {
        String::from_utf8_lossy(&decode(&self.decoded.title_hex)).into_owned()
    }

    fn content_for_debug(&self) -> String {
        String::from_utf8_lossy(&decode(&self.decoded.content_hex)).into_owned()
    }
}
