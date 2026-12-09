# prns-groups

`prns-groups` is end-to-end encrypted group messaging for Reticulum. Group keys
use MLS (RFC 9420) through unmodified `mls-rs`, ciphersuite 0x0001 (X25519,
AES-128-GCM, SHA-256, Ed25519). Each device has its own per-group credential.
One fixed owner adds and removes members. Members fetch records from any
reachable member and return a signed receipt once a record is stored durably.
Local storage is not encrypted.

> **Status: internal alpha.** PRNS Chat uses this library with its author and
> three or four contributors. Security and privacy are deliberately
> underdeveloped. Storage is plaintext, managed groups never refresh keys, and
> nobody has reviewed the cryptography. Do not rely on it to protect anyone.
> [Security](docs/security.md) lists the gaps.

## Who uses it

- PRNS Chat embeds it through the [UniFFI bindings](bindings/uniffi/README.md).
- Rust programs embed the `prns-groups` crate directly. The
  [headless peer](docs/development.md#headless-development-peer) is one example.

## What it does

- Create a group, invite a Reticulum identity, accept or decline, remove a
  member, leave, close, and delete local data.
- Publish opaque application records. The [text profile](profiles/text/README.md)
  encodes chat messages; other schemas use the same API.
- Store every record, its delivery targets and each target's signed receipt.
- Synchronise all groups of one identity over Reticulum Links on a host the
  caller already runs. No server is needed; any member can relay to another.

It does not provide owner transfer, several administrators, periodic key
refresh, history for new members, encrypted storage, padding or anonymity.

## Example

Create a group, invite one identity and send a message. `my_identity` and
`friend` are Reticulum identity hashes. `dir` must be a private directory.
Networking is a separate step; see [usage](docs/usage.md#run-the-network-hub).

```rust
use std::num::NonZeroUsize;
use prns_groups::owned::{LocalOptions, LocalOwner};
use prns_groups::{
    create_request_id, default_group_profile, Clock, ExecutionContext, Intent, Outcome,
    PublicationIntent, Request, SystemClock,
};

// Opening blocks while the worker thread validates the file.
let options = LocalOptions::new(NonZeroUsize::new(64).unwrap(), 8 << 20);
let owner = LocalOwner::create_new(dir.join("groups.redb"), my_identity, options)?;
let client = owner.client();
let now = || ExecutionContext { clock: SystemClock.now() };

let create = Intent::Create { title: "Field team".into(), profile: default_group_profile() };
let request = Request { id: create_request_id()?, intent: create, original_scope: None };
let Outcome::Created(group) = client.execute(request, now()).await? else { unreachable!() };

let scope = Some(client.group_scope(group).await?);
let invite = Intent::Invite { group, recipient: friend };
let request = Request { id: create_request_id()?, intent: invite, original_scope: scope.clone() };
client.execute(request, now()).await?;

let text = Intent::Publish(PublicationIntent::text(group, "Meet at the hut")?);
let request = Request { id: create_request_id()?, intent: text, original_scope: scope };
client.execute(request, now()).await?;
```

Keep each `Request` until its result is known. After a timeout or crash,
submit the same request again; never mint a new ID for the same action.

## Documents

| Document | Contents |
| --- | --- |
| [Design](docs/design.md) | Architecture, the reasons behind it, alternatives, glossary |
| [Security](docs/security.md) | Threat model, owner failure, key lifetime, storage |
| [Protocol](docs/protocol.md) | Enrollment and sync frames, constants, measured costs |
| [Usage](docs/usage.md) | Embedding: storage owner, requests, queries, network hub |
| [Limits](docs/limits.md) | Every limit, LoRa group sizes, skipped-key exposure |
| [Development](docs/development.md) | Build, tests, validation suites, development tools |

## Crates

| Crate | Path | Role |
| --- | --- | --- |
| `prns-groups` | `.` | Enrollment, catalog, client API, scheduling, network hub |
| `prns-groups-core` | [core](core/README.md) | Allocation-free IDs, time, delivery and sync policy |
| `prns-groups-store` | [store](store/README.md) | Transaction coordinator shared by MLS and records |
| `prns-groups-store-redb` | [store/redb](store/redb/README.md) | redb backend (plaintext) |
| `prns-groups-mls` | [security/mls-rs](security/mls-rs/README.md) | MLS adapter and membership policy |
| `prns-groups-service` | [service](service/README.md) | Records, receipts, retention, inventory |
| `prns-group-text` | [profiles/text](profiles/text/README.md) | UTF-8 text record profile |
| `prns-groups-reticulum` | [transport/reticulum](transport/reticulum/README.md) | Sync and enrollment over Links |
| `prns-groups-uniffi` | [bindings/uniffi](bindings/uniffi/README.md) | Swift and Kotlin bindings |
| `prns-groups-test-support` | [test-support](test-support/README.md) | Shared test fixtures |

`security/mls-rs` and `bindings/uniffi` are separate Cargo workspaces. The
others build from `prns-groups/Cargo.toml`.

## Build and test

From the repository root:

```sh
cargo test --locked --manifest-path prns-groups/Cargo.toml --workspace \
  --features prns-groups-reticulum/contact-card,prns-groups/archive
python3 validation/run.py run --suite group-communication-tests --platform current
```

[Development](docs/development.md) lists every suite. Follow the
[contribution guide](../CONTRIBUTING.md).
