# LXMF for Prns

[LXMF](https://github.com/markqvist/LXMF) is the message format of Sideband,
Columba, NomadNet and MeshChat. `prns-lxmf` lets a Prns application read and
write LXMF messages, so it can exchange messages with people who use those apps.

This directory is a Cargo workspace with one crate:

| Crate | What it does |
| --- | --- |
| `prns-lxmf-wire` (`wire/`) | Parses, verifies and composes LXMF messages and delivery announces. `no_std`, no allocation, no networking. |

## What works

| LXMF feature | Status |
| --- | --- |
| Messages | Parses what Python LXMF 1.1.0 accepts, except the [documented deviations](wire/PROVENANCE.md#deviations-from-python-lxmf). Composes unstamped messages that fit one Link packet (title plus content of about 300 bytes). |
| Signatures | Verified against the sender's announced public key. Composing takes a caller-supplied Ed25519 signer. |
| Stamps and tickets | Checked against the receiver's policy. Not generated. |
| Delivery announce | Reads every form Python reads. Writes `[name, nil, []]`: no stamp cost and no compression. |
| Delivery choice | Python's thresholds between a single packet, a Link packet and a Resource. |
| Resources, propagation nodes, paper messages | Not supported. |

## Terms

- **`lxmf.delivery` destination**: the Reticulum destination a person receives
  LXMF messages on. Its 16-byte hash is their LXMF address.
- **Direct delivery**: the sender opens a Reticulum Link to the recipient and
  sends the message over it. A message larger than one Link packet travels as a
  Reticulum Resource.
- **Opportunistic delivery**: the sender sends one encrypted packet to the
  recipient's destination, without a Link. The packet omits the destination
  hash.
- **Stamp**: an optional fifth payload item. A recipient can require a
  proof-of-work stamp of a given cost, or a stamp derived from a ticket it gave
  the sender earlier.

## Example

Read a message that arrived as Link DATA on the local `lxmf.delivery`
destination. The sender's public key comes from its announce.

```rust
use prns_lxmf_wire::{CarrierIngress, MessageView, StampPolicy, WireLimits};

const LIMITS: WireLimits = WireLimits {
    max_wire_bytes: 431,
    max_value_bytes: 431,
    max_container_items: 64,
    max_total_values: 256,
    max_scan_steps: 4_096,
    max_nesting_depth: 8,
};

fn read(
    local: &[u8; 16],
    packet: &[u8],
    sender_public_key: &[u8; 64],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let message = MessageView::parse_ingress(
        CarrierIngress::LinkDataContextNone {
            expected_destination: local,
            payload: packet,
        },
        LIMITS,
    )?;
    let sender = message.bind_source_identity(sender_public_key)?;
    let accepted = message
        .verify_signature(&sender)?
        .apply_stamp_policy(StampPolicy::NotRequired)?;
    Ok(accepted.message().payload().content().as_bytes().to_vec())
}
```

## Tests

```console
cargo test --locked --manifest-path prns-lxmf/Cargo.toml --workspace
```

The tests check every message in the Python LXMF 1.1.0 vectors. Fuzz targets
`lxmf_message_parse`, `lxmf_announce_parse` and `lxmf_msgpack_validate` live in
`validation/fuzz`. [`wire/PROVENANCE.md`](wire/PROVENANCE.md) records where the
code and vectors come from.
