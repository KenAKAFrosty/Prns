# prns-groups-core

Shared types and rules for the group crates. It is `no_std` without `alloc`.
It needs only `thiserror` without default features; `serde` and `uniffi` are
optional. Firmware can use it with caller-owned buffers.

| Module | Provides |
| --- | --- |
| `endpoint`, `publication` | Group, record, endpoint and roster-version IDs; `PublicationMetadata` |
| `time` | `ClockReading` and validity windows. An unknown clock or an interval that overlaps a deadline decides nothing |
| `delivery` | `DeliveryProgress`: which original targets have sent a receipt. Removal and expiry never count as delivery. `UnreadableReason` |
| `retry` | The `PGR1` request token and the retry horizon |
| `ticket` | `StoreIncarnation` and local operation tickets |
| `enrollment` | Structural checks for invitation times and one-member Add and Remove |
| `sync` | `SyncPolicy`: path classification, polling, back-off and per-round budgets. `SyncPhase` and `SyncIssue` |
| `api_error` | `ApiError` and `RejectionReason`, shared by every client |

The core takes facts that the caller has already authenticated. It does no
signature checks, MLS, storage or scheduling.

```sh
cargo test --locked --manifest-path prns-groups/Cargo.toml -p prns-groups-core
```

See the [design](../docs/design.md) and [limits](../docs/limits.md#scheduling).
