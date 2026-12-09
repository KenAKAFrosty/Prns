# prns-groups-service

Records and receipts over one MLS group. A record is opaque application bytes
with a namespace, schema, targets and a validity window. `no_std` with
`alloc`; the caller supplies storage, time and transport.

- `GroupService::new` takes a fixed roster. `new_managed` accepts a roster that
  the caller has already advanced in an authenticated transaction.
- `publish` commits the record, its targets, the change event, MLS state and
  the exact ciphertext in one transaction. A retried request returns the same
  ciphertext; changed input gives `IdempotencyConflict`.
- `receive` checks that the author is the MLS sender, stores the record, and
  queues a receipt if this endpoint is a target. A receipt is accepted only from
  its target. A duplicate envelope returns its earlier result. An envelope this
  member can never read is stored as `Incoming::Unreadable`, with no receipt,
  and `is_settled` lets a puller skip it.
- `snapshot` and `inventory(snapshot, after, kind, recipient, scan_limit)` page
  the envelopes a peer may fetch. A record is listed to its targets except the
  author; a receipt to the author and the targets. Managed groups list only
  envelopes from the current removal period.
- `changes` is a bounded change feed; `progress(record, clock)` reports receipts
  and pending targets.
- `maintain` deletes expired records after 14 days and moves the feed head.
  An idle pass reads only the group's due time. Expiry is never a receipt.
- Limits are stored with the state; a reopen may raise them but not lower them
  (`LimitReduced`). Formats: [protocol](../docs/protocol.md#records-and-receipts).

```sh
cargo test --locked --manifest-path prns-groups/Cargo.toml -p prns-groups-service
```
