# prns-groups-reticulum

Group sync and enrollment over Reticulum Links on a host the application
already runs; it creates no node, identity or task. The `network` feature
(default) adds the Link code and Tokio; without it only the data types remain.

- `destination_config(limits)` and `enrollment::destination_config(limits)`
  add the `prns.groups` and `prns.groups.enrollment` SINGLE destinations to a
  `HostConfig`. Announces carry no group data.
- `Ingress::new` and `enrollment::Ingress::new` return a host event callback and
  a job queue. Unidentified or oversized requests are dropped before queueing.
- `Network::new` (host identity) or `Network::scoped` (one identity on a shared
  host) maps peers to Reticulum identities. `with_link_pool(LinkPool)` reuses
  idle Links, one per remote identity.
- `serve_storage_with_options` answers a sync request from a current reader.
  `serve` and `serve_storage` are read-only and used in tests.
- `reconcile_storage` pulls from one peer: records, then receipts. It fetches
  only envelopes it has not stored, rejected or found unreadable, and counts
  unreadable ones in `SyncReport`. Envelopes commit before the cursor moves.
- `push_storage` submits one retained envelope to its target and stores the
  receipt returned inline.
- The `contact-card` feature reads an enrollment recipient from a verified card.

`prns-groups` (`run_hub`) composes all of this; see
[usage](../../docs/usage.md#run-the-network-hub) and
[protocol](../../docs/protocol.md#sync-frames).

```sh
cargo test --locked --manifest-path prns-groups/Cargo.toml -p prns-groups-reticulum --features contact-card
```
