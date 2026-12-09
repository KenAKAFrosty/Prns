# Group protocol

This document gives the byte formats of `prns-groups`: destinations, enrollment
frames, the record codec, sync frames, constants and measured costs. Every
format is version 1; other versions are refused, and nothing is migrated.
Binary integers are big-endian. [Design](design.md) explains the flows.

## Destinations

Each local identity registers two Reticulum SINGLE destinations. All its groups
share them.

| Destination | Aspects | Request path | Frame limit |
| --- | --- | --- | --- |
| `prns.groups` (sync) | `prns`, `groups` | `/prns/groups/v1/sync` | `Limits::max_frame_bytes` (caller's choice) |
| `prns.groups.enrollment` | `prns`, `groups`, `enrollment` | `/prns/groups/enrollment/v1` | 131072 B (`enrollment::MAX_FRAME_BYTES`) |

- Every frame is a Reticulum request on an identified Link. It travels as a
  Resource when it exceeds the Link MDU. Ingress drops unidentified requests
  before queueing them.
- Announces carry no application data.
- A failed enrollment check sends no reply; the requester times out.

## Enrollment

Enrollment frames are JSON: `{"version":1,"payload":<frame>}`. Replies use the
same wrapper. See [canonical signed encoding](security.md#canonical-signed-encoding)
for how JSON values are written and signed.

| Frame | From → to | Fields | Reply |
| --- | --- | --- | --- |
| `Offer` | owner → invitee | invitation ID, group, title, profile, owner member, recipient, created, expires | `Ack`, `UnsupportedProfile` |
| `Join` | invitee → owner | invitation ID, profile digest, joining member, KeyPackage | `Welcome`, `Expired`, `Cancelled`, `Terminal` |
| `Joined` | new member → owner | invitation ID, roster head it applied | `Ack` |
| `Decline` | invitee → owner | invitation ID | `Ack` |
| `Cancel` | owner → invitee | invitation ID, group, expiry | `Ack` |
| `Sync` | member → owner | member, group, member's roster head | `Control(Some)`, `Control(None)`, `Terminal` |
| `Leave` | member → owner | departure ID, group, owner, member, known head | `Terminal` (the owner removes the member first) |
| `Terminal` | owner → member | signed Removed or Closed statement | `Ack` |

- `Welcome` carries the Add record (member, invitation, request hash, signed
  manifest, MLS Welcome) and the owner's current signed manifest.
- `Control(Some)` carries the next signed manifest and its MLS commit.
  `Control(None)` means the member is current.
- A member is `{rns, endpoint, incarnation, key}`: 16-byte identity hash,
  32-byte endpoint ID, u64 (always 1), 32-byte Ed25519 public key.

### Checks

- `Offer`: the Link identity equals the owner's `rns`; the recipient is this
  identity; the title is 1–128 bytes; the profile is supported.
- `Join`: the Link identity equals the joining member's `rns`; the profile
  digest matches; the KeyPackage fits `max_wire_bytes`; the roster is below
  `max_members` and has no duplicate identity or key.
- `Sync`: the Link identity equals the member's `rns`, and the member is in the
  current roster. A head the owner does not know fails with `Conflict`, so the
  member gets no reply.
- Invitations last 7 days. The unsolicited inbox holds 4 offers, at most 2 per
  identity.

### Roster manifest

| Field | Type | Meaning |
| --- | --- | --- |
| `version` | u8 | 1 |
| `group` | 32 bytes | Group ID |
| `owner` | 16 bytes | Owner identity hash |
| `title` | string | Group title, 1–128 bytes |
| `profile` | `GroupProfile` | Six u32 limits, fixed at creation |
| `parent` | 32 bytes | Head of the previous manifest; zero for Create |
| `revision` | u64 | Equals `epoch` |
| `epoch` | u64 | MLS epoch after the commit |
| `era_epoch` | u64 | Epoch of the last Create or Remove |
| `commit_digest` | 32 bytes | SHA-256 of the MLS commit; zero for Create |
| `kind` | enum | `Create`, `Add` or `Remove(member)` |
| `members` | list | Every member, sorted by endpoint ID |

The signed manifest is `{manifest, signature}`. Hashes:

- Roster head: SHA-256 of the signed manifest's JSON.
- `ControlReference.era`: SHA-256 of the JSON of
  `("prns.groups.era.v1", group, era_epoch)`.
- Profile digest: SHA-256 of the JSON of `("prns.groups.profile.v1", profile)`.

A transition from manifest A to manifest B is accepted only if:

- B verifies under the pinned owner key, with the same group, owner, title and
  profile, and the owner still listed;
- B's revision is A's plus 1, and `commit_digest` is the hash of the commit;
- for `Add`: `era_epoch` is unchanged, all of A's members remain, and exactly
  one member is new;
- for `Remove`: exactly the named member is gone, and `era_epoch` equals the new
  epoch;
- `Create` is never a transition;
- the MLS tree after the commit equals B's member list.

A terminal statement is `{version, group, title, owner, head, revision, kind}`
with `kind` `Removed(member)` or `Closed`, signed like a manifest.

## Records and receipts

Records and receipts are MLS application messages. Their plaintext:

| Record field | Bytes |
| --- | --- |
| magic `PGS\x01`, kind 1 | 5 |
| group ID | 32 |
| author endpoint (ID, u64) | 40 |
| namespace, schema (u32 each) | 8 |
| roster head, era ID | 64 |
| created, deadline (u64 seconds) | 16 |
| nonce | 32 |
| target count (u32), targets (40 each) | 4 + 40·n |
| body length (u32), body | 4 + body |

A record is 205 + 40·n + body bytes. Its ID is
SHA-256(`"prns.groups.service.record.v1\0"` ‖ plaintext).

A receipt is 117 bytes: magic `PGS\x02`, kind 2, group, record ID, target
endpoint and the record's deadline.

The text profile body is `GTX`, version 1, a u16 length, then 1–2048 bytes of
UTF-8: at most 2054 bytes. Its namespace is `0x74657874` and its schema is 1.

An envelope is the exact MLS ciphertext. Its ID is
SHA-256(`"prns.groups.service.operation.v1\0"` ‖ `"receive"` ‖ group ‖ ciphertext).
By the MLS framing, a ciphertext is about 162 bytes longer than its plaintext
(padding is off). A text record is 373 + 40·n + text bytes on the wire when its
plaintext is at least 64 bytes. A receipt measured 279 bytes on the wire.

## Sync frames

Every frame starts with `PGT\x01` and a one-byte opcode. Lengths are u32.

| Opcode | Request | Bytes | Response | Bytes |
| --- | --- | --- | --- | --- |
| 4 Capabilities | group | 37 | max submit size, snapshot flag, snapshot | 50, or 10 without a snapshot |
| 1 Snapshot | group | 37 | snapshot flag, snapshot | 46 |
| 2 Inventory | group, snapshot, after (u64), kind, page size | 90 | snapshot, next (u64), count, items | 57 + 77·k |
| 3 Fetch | group, envelope ID | 69 | envelope ID, length, ciphertext | 41 + W |
| 5 Submit | group, envelope ID, length, receipt allowance, ciphertext | 77 + W | envelope ID, accepted, length, receipt | 42 + receipt |
| 0 Failure | — | — | error code | 6 |

- A snapshot is a 32-byte generation and a u64 head.
- An inventory item is 77 bytes: position (u64), envelope ID, kind, record ID,
  ciphertext length (u32). A decoder requires `count × 77` to equal the rest.
- Inventory lists a record to its targets except its author, and a receipt to
  the record's author and targets. Managed groups list only envelopes published
  since the last removal.
- A pushed receipt is returned inline if it fits 2048 bytes.
- Submit answers `accepted: false` when the receiver rejected the envelope or
  can never read it.
- The largest envelope is `max_frame_bytes − 77`.

| Error code | Name |
| --- | --- |
| 1 | `Unauthorized`: the requester is not a reader of this group |
| 2 | `UnknownGroup` |
| 3 | `InvalidRequest` |
| 4 | `RestartInventory`: the snapshot changed; start again |
| 5 | `Unavailable` |
| 6 | `NotFound` |
| 7 | `OverBudget` |

The local pull cursor is stored as a 173-byte `PGC\x01` value. It never goes
on the wire.

## Exchanges

The byte counts in this section and the next were measured with three members
running the real stack over an in-memory wire with a 500-byte MTU, at
`939fb759b`. Figures described as computed come from the frame sizes above.

**Idle round on a fresh Link:** LINKREQUEST 86, LRPROOF 118, LRRTT 83,
LINKIDENTIFY 211, Capabilities request 147, response 147, LINKCLOSE 99.
Total 891 bytes in 7 packets. Without a known path, add a path request (51 B)
and its announce reply (167 B).

**Idle round on a kept Link:** Capabilities request and response only, 294
bytes in 2 packets.

**Push:** open or reuse a Link, Capabilities, Submit the record, receive the
receipt inline, close. Computed for a 500-byte MTU, as on LoRa: a Submit fits
one packet only for ciphertext up to 323 bytes, and a text record to one target
is over 400 bytes, so every record travels as a Resource.

**Pull:** Capabilities, then Inventory pages for records and then receipts,
then one Fetch per envelope the puller has not stored, rejected or found
unreadable. A hub answers Capabilities with its
snapshot. A peer serving read-only (`serve`, used only in tests) answers with
an error, so each pull from it costs one more request: 246 bytes and 2 packets
(a 147-byte request and a 99-byte error).

**Unreachable peer:** one 86-byte LINKREQUEST, then a timeout. Without a path,
one 51-byte path request instead.

## Measured costs

Measured with three members on the in-memory wire described above. Values are
bytes / packets. "Fresh" opens a Link per exchange; "kept" reuses an idle Link.
A cold path adds the 218-byte path request and reply.

| Exchange | Fresh | Kept |
| --- | --- | --- |
| Push, cold path | 2599 / 15 | 2500 / 14 |
| Push, repeated | 2429 / 13 | 1832 / 8 |
| Idle round | 891 / 7 | 294 / 2 |
| Pull that delivers a record | 3503 / 19 | 2906 / 14 |
| Pull of a record through a relay | 4261 / 21 | 3664 / 16 |
| Full measurement run, fast tuning | 25894 / 150 | 21220 / 110 |
| Full measurement run, constrained tuning | 25734 / 150 | 21060 / 110 |

- A 503-byte record pushed to one target: 13 packets, 2429 bytes, of which 782
  are the record and its receipt.
- A peer that vanishes while its Link is kept costs one Capabilities request on
  the dead Link (147 B), a close (99 B) and a new LINKREQUEST (86 B), once.
- Not measured: radio airtime, collisions, loss, relaying by transport nodes,
  and groups larger than three. [Limits](limits.md#lora-group-sizes) has the
  modelled figures.
