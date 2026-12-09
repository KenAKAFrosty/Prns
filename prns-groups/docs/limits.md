# Group limits

This document lists every limit in `prns-groups`, how groups behave on LoRa,
and how long a member can be offline before MLS refuses its peers. Values are
defaults at `939fb759b`.

## How limits are stored

- The group profile is signed into the group at creation. It never changes.
- Catalog and archive limits are stored when the file is created.
- MLS adapter and service limits are stored in each membership's namespace. A
  later release may raise them; a lower value fails to open with
  `LimitReduced`. The retained-epoch age and the clock skew may move either way.

## All limits

| Limit | Value | Defined in | At the limit |
| --- | --- | --- | --- |
| **Group profile** (`GroupProfile::DEFAULT`) | | `src/profile/mod.rs` | |
| `max_members` | 8 | | Invite returns a storage-full error once members plus pending invitations reach it; Join is refused |
| `max_record_body_bytes` | 2054 | | Publish fails with `InvalidInput` |
| `max_plaintext_bytes` | 16384 | | MLS refuses the message |
| `max_wire_bytes` | 65536 | | MLS refuses the message or KeyPackage |
| `max_snapshot_bytes` | 262144 per snapshot | | A received record or receipt is recorded as unreadable (`StateFull`); any other operation fails and rolls back |
| `max_enrollment_frame_bytes` | 131072 | | The frame is refused |
| Title length | 1–128 bytes | `src/profile/mod.rs` | `InvalidInput` |
| **Requests** | | | |
| Retry horizon | 14 days | `src/profile/mod.rs` (`RETRY_POLICY`) | `Retry { Expired }` |
| Request clock skew | 300 s | same | `Retry { Future }` |
| **Records** (service limits) | | `src/profile/mod.rs` | |
| `max_records` | 256 per group | | Publish returns `StorageFull`; a pushed envelope gets `OverBudget`; a pull fails and retries after back-off |
| `max_targets` | `max_members` | | `InvalidInput` |
| `max_envelopes` | 4096 | | As `max_records`. A record and its receipts use M envelopes, so about 4096/M messages per 14 days |
| `max_changes` | 4096 | | As `max_records` |
| `max_retained_wire_bytes` | 8 MiB | | As `max_records` |
| Validity window | 14 days | | Records expire and are deleted |
| Rejected or unreadable envelope marker | 14 days after it was received | `src/profile/mod.rs` (`maximum_window`) | Maintenance deletes it. Until then the envelope is not fetched again |
| Receipt size reserved per target | 1024 B | `service/src/types.rs` | — |
| **MLS** (`mls_limits`) | | `src/profile/mod.rs` | |
| `max_retained_epochs` | 4 | | The oldest retained epoch is deleted |
| `max_retained_epoch_secs` | 14 days | | The retained epoch is deleted |
| `max_key_packages` | 16 | | KeyPackage creation fails |
| `max_pending_proposals` | 16 | | Further proposals are refused |
| `max_pending_outputs` | 1024 | | New MLS work fails until outputs retire. Rejected and unreadable envelope markers count until they are deleted |
| Skipped generations from one sender | 1024 | `mls-rs` (`MAX_RATCHET_BACK_HISTORY`) | That message and later ones from the sender are recorded as unreadable until the epoch changes |
| KeyPackage lifetime | 365 days | `mls-rs` default | The owner refuses the KeyPackage |
| Minimum clock for a KeyPackage | 3600 s | `security/mls-rs/src/adapter/operations.rs` | `TimeUncertain` |
| **Namespace storage** (`RedbLimits`) | | `src/profile/mod.rs` | |
| `max_live_objects` / `max_live_bytes` | 8192 / 16 MiB | | `StorageFull` |
| `max_value_bytes` / `max_staged_bytes` | 2 MiB / 4 MiB | | `StorageFull` |
| `max_receipts` / `max_changes` / `max_key_bytes` | 4096 / 128 / 256 B | | `StorageFull` |
| **Catalog** (`CatalogLimits`) | | `src/enrollment/indexed/policy.rs` | |
| `max_groups` | none | | Create returns a storage-full error |
| `max_catalog_bytes` | 2 MiB | | `StorageFull` |
| `max_row_bytes` / `max_transaction_rows` / `max_transaction_bytes` | 16 KiB / 128 / 4 MiB | | `StorageFull` |
| `max_maintenance_rows` | 32 per pass | | Maintenance continues next pass |
| Unsolicited invitations | 4 total, 2 per identity | | Further offers are refused |
| Invitation lifetime | 7 days | `src/enrollment/model/mod.rs` | `Expired` |
| **Client** | | | |
| `ClientLimits` | 1 MiB per job, 8 MiB queued | `src/client/inputs/mod.rs` | `InvalidInput` for one job; `Busy` when the total is reached |
| Queue | 1–1024 jobs | `src/owned.rs` | `Busy` |
| Record, message and change pages | 1–100 rows | `src/client/mod.rs` | `InvalidInput` |
| Subscriptions | 32 | `src/observation/mod.rs` | `Busy` |
| Retained submissions | 64 operations, 8 MiB, 128 KiB per row | `src/retained/` | Rejected; unresolved rows are never evicted |
| Sync progress | 32 groups, 256 peers | `src/progress.rs` | Oldest observations are dropped |
| **Network** | | | |
| Enrollment frame | 131072 B | `transport/reticulum/src/enrollment.rs` | Refused before decoding |
| Sync frame | `Limits::max_frame_bytes` | caller | Refused. A group whose envelopes exceed `max_frame_bytes − 77` is refused as unsupported |
| Inline receipt | 2048 B | `transport/reticulum/src/push.rs` | The receipt returns by a later pull |
| Outbound exchanges in flight | 2 | `src/hub/mod.rs` | The next waits |
| Kept idle Links | 4, one per remote identity | `src/hub/mod.rs` | Other peers open a Link per round |
| Hub round budget | 8 requests, 4 envelopes, 256 KiB | `src/hub/mod.rs` | The round ends |
| Consecutive pushes before a pull | 4 | `src/delivery.rs` | The next exchange is a pull |
| Catalog sweep | every 60 s | `src/hub/mod.rs` | — |
| Announce interval | 60 s – 7 days, default 6 h | `src/announces.rs` | Out-of-range values are refused |
| Announce cooldown | 60 s | `src/announces.rs` | `Throttled` |

## Scheduling

`SyncPolicy` (`core/src/sync.rs`) picks a tuning per path. A path is fast when
it has one hop, a local bitrate of at least 64 kbit/s and an RTT of at most
500 ms. Every other path, including unknown ones, is constrained.

| | Fast | Constrained |
| --- | --- | --- |
| Poll after progress | 2 s | 15 s |
| Idle poll | 8 s, capped at 10 s | 60·2^k s, capped at 300 s |
| Failure back-off | 2·2^k s, capped at 300 s | 15·2^k s, capped at 300 s |
| Per round | 8 requests, 4 envelopes, page 32, 64 KiB | 4 requests, 1 envelope, page 4, 4 KiB |

- Jitter adds 0–25%, then the result is capped.
- Only new records count as progress; receipts do not.
- Every pair of members polls, at most every 300 s on constrained paths.
- A kept Link is held 1.5 keepalive intervals when that covers the idle
  ceiling, otherwise 0.9 intervals, so it never pays a keepalive no round uses.

## LoRa group sizes

These figures are modelled, not measured. The model uses the frame sizes
measured with three members on an in-memory wire and the schedule in the code at
`939fb759b`. It assumes one group on one shared channel, 50-byte messages, LoRa
framing, all members online and no collisions.

| Members | Idle bit/s (packets/s) at SF9 | Bytes per message (packets) | SF9 idle / +1 msg/h | LongFast idle / +1 msg/h |
| --- | --- | --- | --- | --- |
| 2 | 15.3 (0.027) | 4458 (18) | 1.2% / 1.9% | 1.6% / 2.7% |
| 3 | 45.7 (0.080) | 14823 (58) | 3.7% / 5.9% | 4.8% / 8.4% |
| 8 | 775.2 (0.978) | 275875 (1259) | 58.0% / 98.8% | 90.0% / 158.7% |
| 20 | 7309.3 (8.016) | 3880301 (20047) | 531% / 1111% | 879% / 1852% |

Largest group that idles and carries 1 message per hour within 10% of the
channel:

| SF7 | SF9 | LongFast (SF11/250) |
| --- | --- | --- |
| 4 (5 needs 13.3%) | 3 (4 needs 12.2%) | 3 (4 needs 17.5%) |

- Idle polling sets the limit from 4 members: every pair still polls every 300 s.
- Link reuse depends on the setting. At SF7 a Link would expire between idle
  rounds, so each round opens a new one. At SF9 a kept Link needs one keepalive
  per gap. At LongFast and SF12 it needs none.
- An idle round at 3 members costs 842 B in 7 packets at SF7, 286 B in 4 at
  SF9, and 246 B in 2 at LongFast.
- A device receipt does not show which path carried a record. Nearby Bluetooth,
  Wi-Fi or TCP routes can bypass the LoRa link under test.

## MLS skipped-key exposure

[Security](security.md#skipped-keys) explains skipped keys. The figures assume
the defaults: 14-day retention, 256 records per group per 14 days, a 256 KiB
snapshot cap and a 1024-generation gap limit. They are computed from those
limits and the 34 bytes mls-rs stores per skipped key.

- **Member offline for D days.** Records older than 14 days expire before it
  returns. Each sender leaves about 18.3·(D − 14) skipped keys behind. At 8
  members (7 senders):
  - D = 28: 1792 keys, about 61 KB (23% of the cap);
  - D = 42: about 122 KB (47%);
  - D = 56: about 183 KB (70%);
  - catch-up adds up to 256·(M − 1) keys for a while, 61 KB at 8 members, so
    the cap is reached at about 60 days. Messages that need more state are then
    recorded as unreadable;
  - at about 70 days every sender's gap exceeds 1024, and its messages are
    recorded as unreadable.
- These figures hold when membership does not change during the absence. An
  Add moves the ended epoch and its keys into a retained epoch for up to 14
  days; each snapshot has its own cap.
- A larger `max_records` shortens both figures in proportion. At 512 records
  per 14 days, gaps over 1024 start at about 42 days.
- **Explicit targets.** Each non-target permanently skips 2 keys per record
  sent to one target. In an 8-member group at the record cap that is 512 keys
  (17 KB) per 14 days: the cap after about 210 days of such traffic.
- A quieter group stretches the absence figures: at 5 records a day, multiply
  the days beyond 14 by 3.7.
