# Signed contact cards

`prns-contact-card` encodes and verifies a small signed card that shares one
public Reticulum identity for one service, plus a display name its owner chose.
A card can travel as raw bytes, as a base64url token, or as a
`rns-contact://v1/<token>` URI, so it fits in a QR code, a link, a file or an NFC
tag. This crate implements the formats, not those transports.

The default build is `no_std` and allocation-free: every function writes into a
buffer the caller provides. Features:

| Feature | Adds |
| --- | --- |
| `prns-identity` | `ContactCardSigner` for `prns_core::identity::PrivateIdentityMaterial`, and `encode_identity` |
| `alloc` | `api`: the same functions with owned `Vec<u8>` and `String` values |
| `uniffi-bindings` | Swift and Kotlin exports of `api`, generated with UniFFI (used by `prns-identities-uniffi`) |

Version one is a draft application-level format. It is not part of the
Reticulum protocol and does not change Reticulum packets.

## Example

```rust
use prns_contact_card::{decode_uri, encode_identity, encode_uri, service_name_hash, verify};
use prns_contact_card::{MAX_CARD_BYTES, MAX_URI_BYTES};

let service = service_name_hash("example.telemetry");
let mut card = [0; MAX_CARD_BYTES];
let length = encode_identity(&identity, &service, "Sensor 4", &mut card)?;
let mut uri = [0; MAX_URI_BYTES];
let uri_length = encode_uri(&card[..length], &mut uri)?;

// On the receiving side:
let mut received = [0; MAX_CARD_BYTES];
let length = decode_uri(scanned_text, &mut received)?;
let contact = verify(&received[..length])?;
assert_eq!(contact.service_name_hash(), &service);
```

`examples/telemetry_contact.rs` is a complete consumer that verifies a card,
accepts only its own service, and round-trips the URI.

## What a verified card means

`verify` checks the framing and a strict Ed25519 signature, and derives the
identity hash and the service destination hash from the signed fields. A
verified card proves that the identity's signing key signed this service and
this name. It does not prove:

- who the person is: `display_name()` returns a `SelfAssertedName`, which the
  application should show next to the identity hash;
- that the sender is nearby, reachable, or holds the X25519 key (Reticulum's
  own key agreement checks that when you connect);
- membership in anything, or any permission.

Cards have **no expiry and no revocation**. Version one has no timestamp or
counter, so an old card, including an old name, can be replayed indefinitely.
Importing the same card twice should be harmless. An application that saved an
identity for a contact must not let a new card silently replace it.

Before importing a card, an application should check that it supports the
card's service and ask the user.

## Signing

`encode_signed` takes `CardFields` (public identity, service name hash, display
name) and any `ContactCardSigner`. The signer receives the exact bytes to sign
and returns an ordinary Ed25519 signature, so the private key never enters this
crate. `encode_signed` verifies the result before writing it, so a signer for the
wrong key is rejected. With the `prns-identity` feature, `encode_identity` signs
with a `PrivateIdentityMaterial` and takes the public fields from it.

## Version-one wire format

All offsets are byte offsets. The format has exactly one service and no optional
extensions. Unknown versions and trailing data are rejected.

| Offset | Bytes | Field |
| --- | --- | --- |
| 0 | 8 | ASCII `PRNSCARD` |
| 8 | 1 | Version, exactly `1` |
| 9 | 1 | UTF-8 display-name byte length, `0..=128` |
| 10 | 64 | Reticulum public identity: X25519 public key then Ed25519 public key |
| 74 | 10 | Reticulum service name hash |
| 84 | name length | Display-name UTF-8 bytes |
| 84 + name length | 64 | Ed25519 signature |

The signature input is the literal bytes `prns.contact-card.v1\0` followed by
every wire byte before the signature. `\0` is one zero byte. The public key and
the signature's R point must be non-identity, prime-order Edwards points, and
verification uses `verify_strict`.

The display name is not normalized. Empty names and Unicode are allowed. Control
characters, U+2028/U+2029, and the bidi controls U+061C, U+200E/U+200F,
U+202A..U+202E and U+2066..U+2069 are rejected.

Hashes use SHA-256, truncated to the first bytes:

```text
service_name_hash = SHA256(UTF8(fully_qualified_dotted_service_name))[0..10]
identity_hash     = SHA256(public_identity)[0..16]
destination_hash  = SHA256(service_name_hash || identity_hash)[0..16]
```

The token is unpadded base64url of the complete card. Only `A-Z`, `a-z`, `0-9`,
`-` and `_` are accepted, and unused bits in the last character must be zero.
The URI is exactly `rns-contact://v1/<token>`, with no query, fragment, trailing
slash or percent encoding. Pass the original text to `decode_uri`; a generic URL
parser may normalize it into a form this decoder rejects.

A card is 148–276 bytes, its token at most 368 bytes and its URI at most 385
bytes. On any error the caller's output buffer is left unchanged.

`tests/vectors/portable-v1.json` holds fixed public test vectors (no real keys)
for four cards across three services. The tests verify each card and re-derive
every hash, token and URI from it.
