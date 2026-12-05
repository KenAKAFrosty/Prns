# Identity catalog encoding

`prns-identities-codec` turns a `prns-identities-core` `Catalog` into bytes for
storage and back. It is `no_std`, allocation-free and forbids unsafe code; the
caller owns every buffer.

- `max_encoded_len::<IDENTITIES, OPERATIONS, SERVICES>()` bounds the encoded
  size, or returns `None` if it cannot be represented.
- `encode(&catalog, &mut bytes)` validates the catalog and returns the length.
- `decode(&bytes, &mut catalog)` fills the caller's catalog and validates it.
  After any error the buffer holds no usable catalog; there is no fallback to an
  empty one.
- `encode_create_request`, `encode_operation_result` and their `decode_`
  counterparts do the same for the creation records `prns-identities` stores.

Checksums, atomic writes, locking, encryption and rollback protection belong to
the storage adapter. The codec cannot notice a bit flip that happens to produce
another valid catalog.

## Format

Codec version 1, carrying core catalog format 1. Integers are big-endian.

| Offset | Field |
| --- | --- |
| 0 | Magic `PRNSIDC1` |
| 8 | Codec version, `u16` |
| 10 | Identity, operation and service capacities, three `u32` |
| 22 | Core catalog format, `u16` |
| 24 | Incarnation, 16 bytes |
| 40 | Revision, session, issued sequence, completed floor: four `u64` |
| 72 | Every identity slot, then every operation slot |

Each slot is a tag (0 absent, 1 present) and the record. Text is a `u16` length
and UTF-8 without control characters; an absent published name is the absent
tag, never empty text. Field order and enum tags are defined in `src/lib.rs`.

Decoding rejects an unknown version, capacities that differ from the receiving
catalog, unknown tags, bad lengths or text, trailing bytes and invalid lifecycle
state, with `Error::Invalid` carrying the core `Fault` for the last case. There
is no migration from earlier versions; changing capacities means a new store.
