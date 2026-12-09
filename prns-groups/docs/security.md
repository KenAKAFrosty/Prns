# Group security

This document states what `prns-groups` protects, what it does not, and what an
application must do when the owner fails. It is not an audit.

> **Internal alpha.** Security and privacy are deliberately underdeveloped.
> Local storage is plaintext, managed groups never refresh keys, and nobody has
> reviewed the cryptography. Build on it only where a compromise is harmless.

## What is protected

- Record and receipt contents are MLS application messages: AES-128-GCM,
  signed with each sender's Ed25519 key. Only current members can read them.
- Every sync and enrollment exchange runs inside an identified Reticulum Link.
- A removed member cannot read anything sent in later epochs.
- A record's author must be its MLS sender; a receipt's target must be its MLS
  sender.

## Threat model

| Adversary | Can | Cannot |
| --- | --- | --- |
| Relay or radio observer | See announces of each identity's `prns.groups` and `prns.groups.enrollment` destinations, the destination each Link goes to, and packet sizes and timing. | Read group IDs, rosters, contents or the Link initiator's identity. |
| Non-member that knows a group ID | Send a sync request for that ID over an identified Link, and learn whether the member is active in that group. A member that is active answers `Unauthorized`. A member that does not store the group, or has not finished joining, is leaving, was removed or has closed it, sends nothing. Send unsolicited enrollment frames. | Read inventory or envelopes. Fill more than 4 invitation slots, or 2 from one identity. |
| Current member | Read every record, including records it is not a target of. See inventory metadata of every peer it syncs with. Copy plaintext. | Change membership. Forge another member's records or receipts. |
| Removed member | Keep everything it already received. Read messages sent in the old epoch by members that have not yet processed the removal. | Read anything in later epochs. |
| Compromised member device | Read all current and future traffic until the owner removes it. Read the device's stored history, keys and skipped keys. | Change membership. |
| Compromised owner device | Everything a member can do, plus add any key under any identity, remove members, close the group, and show different histories to members who cannot compare. | Be detected or removed by members. |
| Holder of a database file or backup | Read all stored plaintext, signing keys and MLS secrets for that identity. | Nothing is protected at rest. |

## Credentials and the roster

- A member's MLS credential is a Basic credential. Its identifier is a random
  32-byte endpoint ID followed by a big-endian u64 that is always 1.
- Each membership generates a fresh Ed25519 signing key on the device. The
  private key is stored in the catalog in plaintext.
- The credential proves nothing by itself. The owner signs a roster mapping
  each Reticulum identity hash to one credential, and a commit is accepted only
  if the resulting MLS tree equals that roster.
- The owner's own key is bound by the Link: an Offer is accepted only from the
  Reticulum identity the Offer names as owner. Accepting pins that key.
- A Join is accepted only from the identity it names. A Sync is accepted only
  from a current member's identity.
- No member signs its MLS key with its Reticulum identity key. The binding rests
  on the owner alone.
- Contact names are display hints. They prove nothing.

## Canonical signed encoding

This covers roster manifests and terminal (Removed or Closed) statements.

- The signed message is `b"prns group enrollment manifest v1\0"` followed by
  `serde_json::to_vec` of the value. The signature is Ed25519 by the owner's
  per-group key.
- Verifiers re-serialise the decoded struct; they do not check the received
  bytes. The signed form is therefore exactly what `serde_json` 1.x writes for
  these Rust structs:
  - fields in declaration order, no whitespace;
  - integers in decimal;
  - fixed byte arrays (`[u8; N]`) as JSON lists of decimal numbers;
  - variable byte fields (`signature`, `commit`, `welcome`, `package`) as
    standard base64 strings;
  - enums externally tagged, for example `"Create"` or `{"Remove":{...}}`;
  - strings with `serde_json` escaping.
- A manifest hash (the roster head) is SHA-256 of the same re-serialised
  signed manifest.
- Consequences:
  - Another implementation must reproduce `serde_json` output byte for byte.
  - Renaming or reordering a field breaks every existing signature.
  - Received JSON need not be canonical. Two spellings of one value verify alike.
- Manifests and terminal statements use the same prefix and key. Their JSON
  differs from the third field: a manifest has `owner` after `group`, a terminal
  statement has `title`. A signature over one therefore never verifies as the
  other.
- The owner's MLS signatures use the same key. mls-rs signs a structure that
  starts with a length byte and `MLS 1.0 `, which never equals the enrollment
  prefix.
- [Protocol](protocol.md#roster-manifest) lists the fields.

## Owner failure modes

There is no owner transfer and no recovery. In every case below the owner role
cannot move to another device.

| Event | Resulting group state | What the app must do |
| --- | --- | --- |
| Owner offline | Members keep exchanging records. Invitations, joins, removals, Leave and Close wait. Members do not learn of changes. | Show that membership changes are pending. Nothing else. |
| Owner device lost | Permanent version of the above. Nobody can be added or removed, including a compromised member. Leave never completes. Close is impossible. | Tell members the group is frozen. Create a new group from another device and invite the members. Members delete the old group or keep it read-only. |
| Owner device compromised | The attacker holds the owner's signing key and MLS state. It can read everything, add arbitrary keys, remove members, close the group, or fork it. Members cannot detect or expel it. | Abandon the group. Create a new one from a clean device and re-invite members by a trusted channel. Members delete the old group; Leave does not help because the owner processes it. |
| Owner restored from backup | Nothing detects the restore. Members whose roster is newer than the backup send Sync with a head the owner does not know (`Conflict`), or are missing from its roster. The owner sends them no reply, so they never see another change. Members at or behind the backup accept the owner's new commits. The group splits in two. The owner also reuses message keys; see [restored devices](#restored-devices). | Never restore a group file onto a live group. Treat it as owner loss and create a new group. |

## Restored devices

Nothing in the code detects that a group file was restored from a backup or
copied to another device. The handling below is what follows from mls-rs and
the sync code; nothing repairs it. A restored owner or member:

- has an MLS ratchet that is behind, so it encrypts new records and receipts
  with message keys it had already used after the backup was taken;
- cannot be read by any peer that received the earlier message under that key,
  because mls-rs deletes a key after use. Those peers record the new message as
  unreadable (`KeyConsumed`), send no receipt and keep pulling; see
  [unreadable envelopes](#unreadable-envelopes). The author's delivery view
  shows them as missing that record;
- is read normally by peers that never received the earlier message;
- gets the same AES-GCM nonce for two messages under one reused key with
  probability 2^-32 per pair. mls-rs XORs a random 4-byte reuse guard into each
  nonce; nothing else prevents a repeat.

## Forward secrecy and post-compromise security

Managed groups have no key refresh. A compromised member device can read all
future traffic until the owner removes it.

- The epoch changes only when the owner adds or removes a member. A static
  group stays in one epoch for its whole life.
- Owner commits carry exactly one Add or one Remove and an update path. The
  owner's leaf keys rotate then; members' leaf keys never rotate.
- Members cannot propose updates. The owner refuses member proposals.
- The adapter has a `rekey` operation for fixed-membership groups. The managed
  client never calls it.
- Within an epoch, MLS deletes each message key after use. This gives little
  in practice: records are stored in plaintext, up to 4 prior epochs are kept
  for up to 14 days, and skipped keys are kept (next section).

## Skipped keys

MLS keeps the key of every message generation a member skipped, so it can
decrypt that message later.

- Each key is 34 bytes. A key stays until its message arrives or its epoch is
  deleted. Nothing else evicts it.
- An epoch change does not delete them. After an Add, the ended epoch and its
  keys stay as a retained epoch for 14 days after this member saw it end, or
  until 4 newer retained epochs exist. Only a Remove, this member's own removal
  or retiring the group's MLS state (on Close) deletes retained epochs at once.
- Each snapshot, current or retained, is capped by the profile's
  `max_snapshot_bytes`, 256 KiB by default. With 4 retained epochs, one group's
  MLS state can reach 5 snapshots, 1.25 MiB. A received record or receipt that
  would exceed a cap is recorded as unreadable (`StateFull`); any other
  operation fails and rolls back. At the cap, every message that needs more
  state, such as one that skips a generation, is unreadable until the owner
  starts a new epoch. In-order messages that fit still arrive.
- A gap of more than 1024 generations from one sender is recorded as unreadable
  (`GenerationGap`). Later messages from that sender stay unreadable until the
  epoch changes. In a managed group only the owner can change the epoch, and
  only by adding or removing a member.
- Causes:
  - A member offline longer than the 14-day retention never receives what
    expired meanwhile.
  - A record with explicit targets is never sent to non-targets, so they skip
    the record and its receipts forever.
  - Catch-up fetches records before receipts, which skips receipt
    generations until the receipt pass.
- [Limits](limits.md#mls-skipped-key-exposure) gives the numbers.

## Unreadable envelopes

Some envelopes a member can never read. The receive records them instead of
failing:

| Reason | Cause |
| --- | --- |
| `KeyConsumed` | The key for that generation was already used, for example by a sender restored from a backup |
| `GenerationGap` | The sender is more than 1024 generations ahead |
| `EpochUnavailable` | The epoch is older than the current one and no longer kept |
| `StateFull` | Reading it would push the MLS state over the snapshot cap |

- MLS state does not change. The member stores `Incoming::Unreadable(reason)`,
  appends `ChangeKind::Unreadable { envelope, reason }` to the change feed,
  keeps no envelope and sends no receipt.
- The author never gets a receipt from this member, so its delivery view shows
  the member as missing that record.
- The pull counts it, carries on and saves its position. The member does not
  fetch that envelope again from any peer. It also skips receipts for a record
  it neither holds nor has expired.
- A pull that meets `StateFull` reports `SyncIssue::GroupStateFull` for that
  peer. Messages that need more state keep being recorded this way until the
  owner adds or removes a member; the code has no other way out.
- Maintenance deletes the marker 14 days after it was received. If the clock
  was unknown then, the 14 days start at the first pass with a trusted clock.
- A pushed envelope that is unreadable is answered with `accepted: false`.

These still fail the receive, store nothing and stop the pull from that peer at
that envelope, as any error does:

- a message from a later epoch, which becomes readable once the member applies
  the commit;
- a message that fails AEAD or decoding;
- a local storage failure.

## KeyPackage lifetime

- Accepting an invitation creates one KeyPackage with a fresh credential, in
  that membership's own namespace.
- The lifetime is the `mls-rs` default: 365 days from creation. It is not
  overridden. The invitation itself expires after 7 days.
- The adapter refuses to make a KeyPackage when the clock reads under 3600 s.
- Declining an invitation creates no KeyPackage.
- The private key stays in the namespace until a Welcome is processed, when
  mls-rs deletes it. Nothing else deletes it while the group is stored. If the
  owner answers the Join with `Expired` or `Cancelled`, or never answers, the
  private key stays on disk until the application deletes the group locally
  (`DeleteLocal`).

## Metadata

- No padding. A text record's ciphertext is 373 + 40·targets + text bytes long
  (for plaintext of at least 64 bytes). Anyone holding the ciphertext learns the
  body length and target count.
- The MLS envelope shows the group ID and epoch to the Link peer.
- Inventory shows each peer's record and receipt IDs, kinds, sizes and order.
- Announces carry no application data, but tie each identity to the group
  service.
- Relays see Link packets padded to 16 bytes, plus their timing.

## Local storage

- One redb file per identity, file mode 0600 in a private directory. Only Unix
  is supported; other platforms return `UnsupportedPlatform`.
- Nothing is encrypted at rest: signing keys, epoch secrets, skipped keys,
  KeyPackage private keys, records, titles and rosters.
- Deletion is logical. redb pages, filesystem snapshots and backups can keep
  deleted data.
- Some buffers are zeroised. `mls-rs` serialisation and the OS still make
  plain copies.
- There is no rollback protection. An older copy of the file opens normally.

## Other limits

- Targets select who should return receipts. They do not limit who can decrypt.
- A receipt shows that a device stored a record, not that a person read it.
- A member that has not yet processed a removal keeps sending in the old epoch,
  which the removed member can still read.
- Strangers can fill the unsolicited invitation inbox with many identities.
- `mls-rs` can allocate and compute before the adapter checks the 256 KiB state
  cap.

## Code to review

- Membership policy and credentials: `security/mls-rs/src/policy.rs`.
- Roster manifest and terminal statements: `src/enrollment/model/mod.rs`.
- Enrollment handling and transition checks: `src/enrollment/protocol.rs`.
- Inventory visibility: `service/src/service/inventory.rs`.
