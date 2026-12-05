# Provenance of `prns-lxmf-wire`

## Source

The parser, MessagePack scanner, composer and stamp checks were written by the
author of this crate in
[evelant/reticulum-rs-firmware](https://github.com/evelant/reticulum-rs-firmware)
(commit `a333f703f08c4fd03c1d1f2576d74b26b70a6e26`), under MIT OR Apache-2.0,
and moved here by the same author. They were written from LXMF's observable
wire behaviour; no Python source is copied or translated.

## Reference behaviour

The reference is Python LXMF 1.1.0 (commit
`795fdaa2b0777c13033787d933d1afc94a2377cb`) with Python Reticulum 1.5.2 (commit
`ea98db4f53dcf0defc0e71a16e60d28b1229c4e6`), as pinned in
`interop/python/requirements-lxmf-1.1.0.txt`. The generator
`interop/python/generate_lxmf_1_1_0_vectors.py` checks the digests of
`LXMessage.py`, `LXStamper.py` and the vendored `umsgpack.py` before writing
`interop/vectors/lxmf-1.1.0-v1.json`. The vectors use public, deterministic test
identities only. The Rust tests check the committed vectors and the digests of
the generator and its requirements file.

Python LXMF and Reticulum are under the Reticulum License. They are installed
separately as test references and are not part of this crate.

To regenerate the vectors, install the pinned requirements into a Python 3.13
virtual environment and run, from `prns-lxmf/wire`:

```console
python interop/python/generate_lxmf_1_1_0_vectors.py
python -m unittest discover -s interop/python -p 'test_*.py'
```

## Deviations from Python LXMF

Python LXMF decodes a payload with `umsgpack` and keeps whatever it finds. This
crate accepts the same messages, with these exceptions.

| Input | Python LXMF 1.1.0 | This crate | Reason |
| --- | --- | --- | --- |
| Timestamp that is not float64 | Kept as received | `WireError::InvalidTimestamp` | Python senders always send `time.time()`, a float64. Other types have no defined meaning, and the message ID covers the received bytes, so the value cannot be converted. |
| Title or content that is neither binary nor string | Kept; decoding it as text fails later | `WireError::InvalidTitle`, `WireError::InvalidContent` | The value cannot be text. |
| Fields that are not a map | Kept as received | `WireError::InvalidFields` | LXMF defines fields as a dictionary keyed by field ID, and every consumer reads it as one. |
| Bytes after the payload array | Ignored, but included in the message ID | `WireError::TrailingBytes` | Signed bytes that no field exposes would let two readers disagree about what was signed. |
| Map keys that are floats, arrays or datetime extensions | Accepted; arrays become tuples | `WireError::UnsupportedMapKey` | Python's equality for these (`1 == 1.0 == True`, tuple contents) is not modelled, so duplicate detection would not be exact. |
| Duplicate map keys | The last value wins | `WireError::DuplicateMapKey` | The fields view would be ambiguous, and a re-encoded stamped payload would differ from the signed one. |
| MessagePack extension type −1 | Decoded as `datetime` | `WireError::UnsupportedTimestampExtension` | Re-encoding a `datetime` is not byte-exact, which the stamped-payload check needs. |
| Stamped payload whose first four items re-encode differently | Accepted; the ID covers the re-encoded bytes | `WireError::NonCanonicalStampedPayload` | The parser borrows its input and does not re-encode. It accepts a stamped payload only when re-encoding would not change it. |
| Ed25519 key or signature point outside the prime-order subgroup | Left to the `cryptography` package (behaviour not checked) | `SignatureError::NonPrimeOrderPublicKey`, `SignatureError::NonPrimeOrderSignaturePoint` | Refuses malleable signatures outright. |
| Proof-of-work stamp that is not 32 bytes | Checked as proof of work at any length | `StampView::Unrecognized`; refused when a stamp is required | Python's generator always produces 32 bytes. |
| Display-name whitespace | `str.strip()` | `str::trim` | Rust's whitespace set excludes U+001C to U+001F, which Python strips. |
| Size and depth of MessagePack values | Unbounded | Bounded by the caller's `WireLimits` | Bytes come from unauthenticated peers. |

Accepted as Python accepts them:

- title and content encoded as MessagePack strings;
- payload arrays with more than five items, where items after the stamp are
  ignored;
- any value as the stamp when the receiver requires none;
- announce app data in the raw UTF-8 form and arrays of any length, where
  unreadable names and non-integer stamp costs read as absent.

Each rejection above has a Rust test under `tests/corpus`. The Python vectors do
not yet include a case for each one, because regenerating them needs the pinned
Python packages.
