# prns-group-text

The text record profile. It encodes UTF-8 chat text as the body of a generic
group record. `no_std` without `alloc`; it depends only on `prns-groups-core`.

- Namespace `0x74657874` ("text"), schema 1.
- Body: `GTX`, version byte 1, a big-endian u16 length, then 1–2048 bytes of
  UTF-8. At most 2054 bytes (`MAX_ENCODED_BYTES`).
- Decoding borrows the input. Encoding writes into a caller buffer and checks
  its size first.
- Unknown versions, invalid UTF-8, truncation and trailing bytes are errors.
  Text is kept exactly, including whitespace and line breaks.

```rust
use prns_group_text::{Text, MAX_ENCODED_BYTES};
let mut buffer = [0; MAX_ENCODED_BYTES];
let encoded = Text::new("Meet at the trailhead")?.encode(&mut buffer)?;
assert_eq!(Text::decode(encoded)?.as_str(), "Meet at the trailhead");
```

The record around the body supplies the group, author, time and targets. The
body never overrides them. There are no attachments, edits, reactions or read
markers. This is not LXMF.

```sh
cargo check --locked --manifest-path prns-groups/Cargo.toml -p prns-group-text --target thumbv6m-none-eabi
```
