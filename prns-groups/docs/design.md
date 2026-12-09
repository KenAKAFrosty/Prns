# Group design

This document explains how `prns-groups` is built and why. Read the
[README](../README.md) first. [Protocol](protocol.md) has the byte formats,
[security](security.md) the threat model and [usage](usage.md) the API.

## Architecture

```text
 application (Rust, or Swift/Kotlin through bindings/uniffi)
        │  Client: Request / Intent, queries
 prns-groups ── enrollment and catalog, storage worker, hub (network futures)
        │                                   │
 prns-groups-service ── records, receipts   prns-groups-reticulum ── frames, Links
        │                                   │
 prns-groups-mls ── mls-rs + policy         caller's Reticulum host
        │
 prns-groups-store ── one transaction ── prns-groups-store-redb ── redb file
        │
 prns-groups-core ── IDs, time, delivery and sync policy (no_std, no alloc)
```

- `core` and the text profile are `no_std` without allocation. `store`,
  `service` and the MLS adapter are `no_std` with `alloc`. The MLS adapter
  builds for `thumbv7em-none-eabihf` and `riscv32imac-unknown-none-elf`.
- The redb backend, enrollment, the client and the transport use `std`.
- There is no complete embedded group member. A board can forward group
  traffic without being a member.

### Storage

- One redb file holds everything for one local Reticulum identity.
- The catalog lists groups, invitations, request results and deletion records.
- Each membership has its own namespace, identified by a `StoreIncarnation`.
  It holds MLS state, records, receipts and outgoing ciphertext.
- Every operation is one redb transaction with `Durability::Immediate`.
- Storage is plaintext.

### Execution

- All storage work runs on one storage worker. `LocalOwner` starts a dedicated
  thread; an embedder can supply its own worker through the `Submit` trait.
- `Client` is a cloneable handle. Its async methods queue a job and wait for
  the reply. Dropping the reply does not cancel the job.
- The network hub, `run_hub`, is a future on the caller's Tokio runtime. It uses
  the caller's Reticulum host. The library starts no Reticulum node.

### Publishing a record

1. The caller builds a `Request`: an ID, an `Intent::Publish`, and the roster
   version it saw (`group_scope`).
2. The worker looks up the request ID. A finished request returns its stored
   result without encrypting again.
3. In one transaction, MLS encrypts the record. The service stores the record,
   its targets and the exact ciphertext, and the store records the result.
4. Only after the commit can the hub push or serve that ciphertext.

### Receiving a record

1. The hub pulls an envelope from a peer, or a peer pushes one.
2. In one transaction, MLS decrypts it. The service checks that the author is
   the MLS sender and that the validity window holds, then stores it. If this
   device is a target, the same transaction records that a receipt is owed.
3. A second transaction encrypts the receipt. If the device stops in between,
   the owed receipt is encrypted later.
4. The receipt returns on the push response or on a later pull.

A receive can also end in one of three other ways:

- The record authenticates but the service rejects it. The advanced ratchet
  and the rejection are stored, so the ciphertext is never processed twice.
- This member can never read the envelope, for example because its key was
  already used. An unreadable marker is stored, MLS state is unchanged and no
  receipt is sent. The envelope is not fetched again; see
  [unreadable envelopes](security.md#unreadable-envelopes).
- Any other MLS failure, such as a message from a later epoch, stores nothing.
  The transaction is discarded and the pull from that peer stops at that
  envelope.

### Membership

- The owner signs a roster manifest for every membership change. Each manifest
  names its parent, so the manifests form a chain. Its revision equals the MLS
  epoch. See [the manifest](protocol.md#roster-manifest).
- **Create.** The owner creates the MLS group alone and signs revision 0.
- **Invite.** The owner sends an Offer to the recipient's enrollment
  destination over an identified Link. The invitation is valid for 7 days.
- **Join.** On acceptance the recipient makes a fresh credential and KeyPackage
  and sends Join. The owner checks it and commits the MLS Add with the new
  manifest in one transaction. It replies with the Welcome and its current
  manifest hash. The new member applies the chain up to that hash and sends
  Joined.
- **Catch-up.** Members ask the owner for the next manifest with Sync, one
  change per exchange. Only the owner serves membership changes.
- **Remove.** The owner commits an MLS Remove and a new manifest. The removed
  member receives a separate signed Terminal statement. Prior MLS epochs are
  deleted, and records from before the removal stop being offered.
- **Leave.** The member stores its request, stops publishing and syncing, and
  sends Leave. The owner commits the Remove. While the owner is offline the
  request waits.
- **Close.** The owner signs a Closed statement and deletes its MLS state. A
  closed group ID never reopens.
- **Delete local.** Deletes local data for a group. An owner must close first.
  For a member this is not a departure; send Leave first.
- **Rejoin.** A removed identity that is invited again gets a fresh credential
  and a new namespace. The old namespace stays readable until deleted.

Members exchange content with the membership they last saw, even when the owner
is offline. A member cannot know about a change it has not received.

A second mode, fixed membership, is provisioned by a trusted dealer for tests
and the development peer. It has no owner and no enrollment.

### Synchronisation

- **Pull.** For each group and each peer, a member asks for the peer's snapshot.
  If it changed, the member pages the peer's inventory, first records and then
  receipts. It fetches envelopes it has not stored, rejected or found
  unreadable, and stores them.
- **Push.** For each authored record that lacks a target's receipt, the author
  submits the exact ciphertext to that target. The response carries the receipt.
- **Repair.** After 4 consecutive pushes to a peer, the next exchange is a pull.
- **Relay.** Any member serves any other member. A record reaches an offline
  author's peers through whoever holds it. The bytes are unchanged, and the
  author's MLS signature still covers them.
- **Scheduling.** Each group and peer pair has its own schedule. Direct fast
  paths poll every 2 s; other paths every 15 s, backing off to 300 s.
  [Limits](limits.md#scheduling) has the full policy.
- **Links.** The hub keeps up to 4 idle Links, one per remote identity, shared
  by all groups. At most 2 outbound exchanges run at once.
- **Announces.** Each identity announces `prns.groups` and
  `prns.groups.enrollment` every 6 hours by default. Announces carry no data.

## Why MLS / why mls-rs

MLS gives each device its own keys and signs every message by its sender. It
removes a member by moving the group to a new epoch the member cannot read.
Commits cost O(log n). The protocol is standardised (RFC 9420) and has public
security analysis.

`mls-rs` was chosen because:

- It builds as `no_std` with `alloc`, so the same adapter compiles for
  microcontrollers. CI builds it for two embedded targets.
- Its storage traits let the caller store group and KeyPackage state. The
  adapter stages that state in the same transaction as the record and the
  outgoing ciphertext, so a crash cannot leave them out of step.
- Its RustCrypto provider is pure Rust.
- It is used unmodified at 0.57, so upstream fixes apply directly.

Only ciphersuite 0x0001 is enabled. Commits created here always carry an
update path. External commits are disabled.

## Why a single owner

- MLS needs one order of commits. Two members committing in the same epoch
  fork the group. Reticulum links are intermittent, so there is no reliable
  lock or election. One committer orders every change without consensus.
- The owner's signed manifest binds each Reticulum identity to one MLS
  credential. Every member checks that the MLS tree after a commit matches it.
- Content does not need the owner. Members keep exchanging records while the
  owner is offline.

The cost is that the owner is a single point of failure. While it is offline
nobody can be added or removed. If it is lost or compromised, the group cannot
recover. See [owner failure modes](security.md#owner-failure-modes).

## Why pull sync plus per-device receipts

- **No server.** Any member serves any other. A member that was offline catches
  up from whoever is reachable.
- **Idempotent.** A record ID is a hash of the record, and receivers skip known
  IDs. A pull cursor is only an optimisation; losing one causes a rescan, not a
  loss.
- **Exact bytes.** The ciphertext is stored once and relayed as is. A retry
  never encrypts again, so it never uses a second MLS generation.
- **Push for latency.** When the author can reach a target it submits the
  record directly and gets the receipt back in the same exchange.
- **Receipts mean storage.** A receipt is an MLS message from the target device,
  sent after it stored the record. A successful Link or Resource transfer is not
  a receipt.

The cost is that every member polls every other member. Idle traffic grows with
the square of the group size, which limits groups on LoRa. See
[limits](limits.md#lora-group-sizes).

## Alternatives rejected

| Alternative | Why not |
| --- | --- |
| Reticulum GROUP destinations | One shared symmetric key. No sender authentication, no forward secrecy, and removal needs a new key distributed out of band. |
| Pairwise encryption to each member | Per-message cost grows with group size, and there is no shared membership state to remove someone from. |
| Sender keys | Removing a member needs every member to send new keys pairwise. No post-compromise recovery. |
| Several administrators | Concurrent commits fork the MLS group. Needs consensus that intermittent links cannot provide. |
| Store-and-forward through a non-member (LXMF propagation node or a custodian) | Not implemented. Today only members hold and relay group ciphertext. |

## Open questions

- Owner transfer or recovery after owner loss.
- Key refresh: member updates or periodic owner commits, and how they interact
  with retained epochs and late delivery.
- Lower idle traffic: notifying peers of new data instead of polling every pair.
- Receipts sent only to the author. This leaves MLS generations unread by
  other members; see [skipped keys](security.md#skipped-keys).
- Encrypted local storage.
- A way out of a full MLS state other than a membership change. Today the
  member records state-growing messages as unreadable until the owner adds or
  removes someone.

## Glossary

| Term | Meaning |
| --- | --- |
| Owner | The identity that created the group. The only one that can add or remove members. Fixed for the group's life. |
| Member | A Reticulum identity listed in the current roster. |
| Endpoint (`Endpoint`) | One member's MLS identity in one group: a random 32-byte ID and a number that is always 1 in managed groups. |
| Credential | The MLS Basic credential. It holds the endpoint and is signed by a fresh Ed25519 key for each membership. |
| Roster manifest | Owner-signed list mapping each member's Reticulum identity to its endpoint and signing key. One per change. |
| Roster version (`ControlReference`) | The hash of the current manifest and the ID of the last Create or Remove. Requests carry the version they were built under. |
| Epoch | MLS group version. Each commit starts a new epoch. A manifest's revision equals its epoch. |
| Commit | MLS message that changes membership. Only the owner sends one. |
| Welcome | MLS message that lets a new member join at the current epoch. |
| KeyPackage | A joining device's signed public key and credential. One per accepted invitation. |
| Invitation | The owner's offer to one identity. Valid for 7 days. |
| Record | An application message: namespace, schema, body, targets and validity window. |
| Target | An endpoint expected to return a receipt. Targets do not limit who can decrypt. |
| Receipt | MLS message from a target stating that it stored a record durably. |
| Envelope | The exact MLS ciphertext of a record or receipt, as stored and relayed. |
| Inventory | A peer's ordered list of envelopes it offers for pull. |
| Snapshot | A 32-byte generation and 8-byte head that summarise a peer's inventory. |
| Cursor | How far a pull from one peer has read. Disposable. |
| Request ID (`RequestId`) | A token naming one action. The same ID always returns the same result. |
| `StoreIncarnation` | Identifies one local copy of a membership. A rejoin gets a new one. |
| Profile (`GroupProfile`) | Per-group limits, signed into the group at creation and fixed afterwards. |
| Retained epoch | A prior MLS epoch kept so late messages can still be decrypted. |
| Unreadable marker | A stored note that this member can never read an envelope. The envelope is not fetched again and gets no receipt. |
| Hub | `run_hub`: the future that runs enrollment and sync for every group of one identity. |
