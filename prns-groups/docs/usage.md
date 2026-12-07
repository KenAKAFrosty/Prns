# Using prns-groups

This guide shows how to embed `prns-groups` in a Rust program. The steps are:
open storage, send requests, read results, run the network hub, and shut down.
[Design](design.md) explains the model; [limits](limits.md) lists every bound.

## Cargo features

| Feature | Default | Adds |
| --- | --- | --- |
| `text` | yes | The text profile: `PublicationIntent::text`, `messages`, `message` |
| `network` | yes | `run_hub`, the single-group `run`, announces, diagnostics |
| `archive` | no | Keeps history after removal or close until local deletion |
| `headless` | no | `text`, `network`, a TCP Reticulum host and a multi-thread runtime, for the development peer |
| `dev-fixtures` | no | Trusted-dealer fixtures. Tests and development tools only |
| `uniffi-bindings` | no | UniFFI derives for the bindings crate |

With `default-features = false`, local groups work without a Reticulum host or
async runtime. Only Tokio's `sync` primitives are used.

## Open storage

`owned::LocalOwner` owns one redb file and a dedicated worker thread.

```rust
use std::num::NonZeroUsize;
use prns_groups::owned::{LocalOptions, LocalOwner};

let options = LocalOptions::new(NonZeroUsize::new(64).unwrap(), 8 << 20);
let owner = LocalOwner::create_new(&path, identity, options)?; // first run
let owner = LocalOwner::open_existing(&path, identity, options)?; // later runs
let client = owner.client();
```

- `create_new` makes a new file with a managed catalog. It never overwrites.
- `open_existing` requires a valid catalog for the same identity. It never
  falls back to creation.
- `open_fixed` opens a fixed membership installed earlier by a fixture.
- Construction blocks while the worker opens and validates the file. Call it off
  the UI thread.
- `identity` is the local Reticulum `IdentityHash`. A native adapter can pass
  `LocalIdentity::retain(hash, guard)` to keep a key handle alive as long as the
  worker.

`LocalOptions`:

| Setting | Range or default | Bounds |
| --- | --- | --- |
| `queue_capacity` | 1–1024 | Queued jobs (one more may be running) |
| `cache_bytes` | 1 MiB – 1 GiB | redb page cache |
| `.with_validation_cache_entries(n)` | 64 | Namespaces kept validated in memory |
| `.with_client_limits(ClientLimits)` | 1 MiB per job, 8 MiB queued | Input bytes held by queued jobs |
| `.with_catalog_limits(CatalogLimits)` | see [limits](limits.md) | Catalog size, invitation inbox, per-namespace limits |
| `.with_archive(archive::Limits)` | off | Local history kept after removal (feature `archive`) |

Catalog and archive limits apply only when the file is created. Reopening uses
the stored values.

The path rules (Unix only; other platforms return `UnsupportedPlatform`):

- The parent directory must exist and be private to the user.
- The file is created with mode 0600.
- Symlinks, extra hard links and shared permissions are refused.

`OpenError` variants: `InvalidOptions`, `IdentityMismatch`, `UnsafePath`,
`UnsafePermissions`, `UnsupportedPlatform`, `Io`, `Database`, `Domain`,
`WorkerNotReady`, `WorkerPanicked`. If creation fails, keep the file and try
`open_existing` with the same identity. Never delete it to start over.

To close, call `owner.close()` and await the returned `Completion` before
reopening the same file. Close stops new jobs, finishes queued ones and releases
the database. Dropping the owner starts the same close without waiting.

### Your own storage worker

An application that already owns a redb database can run the jobs itself.
Implement `Submit` for a queue, build `Client::new(Arc::new(queue))`, and on
the worker thread call `GroupManager::create_managed(&db, identity)` or
`GroupManager::open_managed(&db, identity)`, then `manager.execute(job)` for
each job. `tests/enrollment_network.rs` has a complete worker.

A runner wakes for commits made through its own client and that client's
clones. If the application and the runner submit to one store through
different queues, build both clients with
`Client::with_commit_wake(submitter, wake)` and one `CommitWake`, so a commit
through either wakes the runner at once instead of at its next sweep.

## Requests

Every change is a `Request` executed with an `ExecutionContext`:

```rust
use prns_groups::{create_request_id, Clock, ExecutionContext, Request, SystemClock};

let request = Request { id: create_request_id()?, intent, original_scope };
let outcome = client.execute(request, ExecutionContext { clock: SystemClock.now() }).await?;
```

- `create_request_id` returns `PGR1`, an 8-byte creation time and 20 random
  bytes. A request can be retried for 14 days.
- Keep the request until its result is known. After a timeout, crash or
  `Unavailable`, send the same request again; it returns the original result
  and does nothing twice.
- Never create a new ID for the same action. The same ID with different input
  fails with `RequestConflict`.
- `admit_execute` queues the job synchronously and returns a future.
  Dropping that future does not cancel the job.

`original_scope` records the membership the request was built under:

- `None` for `Create`, `Respond`, `CancelInvitation` and `DismissInvitation`.
- `Some(client.group_scope(group).await?)` for every other intent.
- `OriginalScope::Unjoined(incarnation)` to delete a group that never finished
  joining.

If membership changed before the request ran, it fails with `StaleMembership`.

| Intent | Who | Outcome |
| --- | --- | --- |
| `Create { title, profile }` | anyone | `Created(GroupId)` |
| `Invite { group, recipient }` | owner | `Invited(InvitationId)` |
| `Respond { invitation, accept }` | invitee | `Saved` |
| `CancelInvitation { invitation }` | owner, before the join commits | `Saved` |
| `DismissInvitation { invitation }` | either side, after it finished | `Saved` |
| `Publish(PublicationIntent)` | member | `Published(RecordId)` |
| `RemoveMember { group, member }` | owner | `Saved` |
| `Leave { group }` | non-owner member | `Saved` |
| `Close { group }` | owner | `Saved` |
| `DeleteLocal { group }` | anyone; an owner must close first | `Saved` |

`Saved` means stored locally. It does not mean other devices know yet.

### Errors

`ApiError` has these variants:

| Variant | Meaning | Action |
| --- | --- | --- |
| `InvalidInput` | Malformed request | Fix the input |
| `Rejected { reason }` | Definite refusal; see below | Do not retry unchanged |
| `Retry { reason }` | The request token is invalid, expired or from the future | Check history before any new request |
| `Busy` | Queue or input budget full | Retry the same request later |
| `StorageFull` | A storage limit is reached | Retry the same request after maintenance |
| `Unavailable` | The worker stopped, the reply was lost, or a storage or MLS step failed without a definite result | Retry the same request |
| `NotProvisioned`, `Configuration`, `Corrupt`, `Clock` | Setup, stored data or clock problem | Report |

`RejectionReason`: `StorageCapacity`, `InvalidInput`, `NoRecipients`,
`RequestConflict`, `InvitationExpired`, `NotFound`, `MembershipConflict`,
`NotOwner`, `NotJoined`, `AuthenticationFailed`, `AlreadyJoined`,
`GroupClosed`, `OwnerMustClose`, `MemberNotFound`, `StaleMembership`,
`UnsupportedVersion`, `UnsupportedProfile`.

## Publishing records

```rust
use prns_groups::{Intent, PublicationIntent, Targets};
use prns_groups_core::{NamespaceId, SchemaId};

let intent = Intent::Publish(PublicationIntent {
    group,
    namespace: NamespaceId(0x7465_6c65),
    schema: SchemaId(1),
    targets: Targets::OtherMembers,
    body: reading.encode().to_vec(),
});
```

- The application chooses the namespace and schema. The library does not read
  the body.
- `Targets::OtherMembers` expects a receipt from every other member.
  `Targets::Explicit(list)` names endpoints; the list must be sorted, unique and
  not empty.
- Targets only choose who should send a receipt. Every member can decrypt.
- The body must fit the profile (2054 bytes by default).
- `PublicationIntent::text(group, &str)` builds a text record (feature `text`).

## Reading

| Method | Returns |
| --- | --- |
| `conversations(after, PageLimits)` | Group summaries |
| `conversation(group, PageLimits)` | One group's detail and roster version |
| `members(group, after, PageLimits)` | Roster page with identity, endpoint and owner flag |
| `invitations(now, after, PageLimits)`, `invitation(id, now)` | Incoming and outgoing invitations |
| `records(group, before, limit, clock)` | Records, newest first, across every local copy of the membership |
| `record(group, incarnation, id, clock)` | One record |
| `messages(...)`, `message(...)` | Text records, decoded |
| `delivery_progress(group, incarnation, id, clock)` | Receipt counts and pending targets |
| `delivery_targets(group, incarnation, id, after, PageLimits)` | Each target and whether it sent a receipt |
| `changes(group, after, limit)` | The change feed |
| `synchronization_progress(group)` | What the hub last saw for each peer |

- `limit` for records, messages and changes is 1–100.
- A page can be empty and still have a continuation. Follow `next` or
  `next_before` until it is `None`.
- If a member page reports a different roster version than the previous page,
  start that roster again.
- Records, messages and invitations carry a `direction`: `Incoming` or
  `Outgoing`.
- `synchronization_progress` reports scheduling, not delivery. Only receipts
  show delivery. It returns:
  - `runner`: `Running` or `Stopped`;
  - `coverage`: `Complete` when every peer of the last seen roster is listed,
    otherwise `Partial`;
  - per peer: `phase`, `outbox` (`Unknown`, `Empty` or `Pending`), the retry
    delay, the failure count and `last_issue`.
- `last_issue` is `GroupStateFull`, with phase `StorageBlocked`, after a pull
  from that peer recorded an envelope as unreadable because this member's MLS
  state is at its cap. Envelopes that need more state keep being missed until
  the owner adds or removes a member.

### Keeping a view up to date

1. Call `client.subscribe()` before the first read. Await
   `observation.next()` for a hint that something changed, then re-read. One
   pending hint is kept; hints are not events. At most 32 subscriptions.
2. To keep a derived view, store a `ChangeToken` from `changes` with the view.
   Read `changes(group, Some(token), limit)` to update it. Change kinds are
   `Published`, `Received`, `Receipt`, `ReceiptQueued`, `Rejected` and
   `Unreadable`. `Unreadable { envelope, reason }` is an envelope this member
   can never read; it has no record and no receipt. See
   [unreadable envelopes](security.md#unreadable-envelopes).
3. If `history_pruned` is true, records were removed by expiry. Rebuild the
   view from `records` into a new copy, then replay `changes` from the token
   captured before paging. Replace the old view only when the rebuild succeeds.
4. If `current_incarnation` changes during paging, the member rejoined. Start
   again.

## Membership lifecycle

| Action | Locally | Elsewhere |
| --- | --- | --- |
| Invite | Invitation stored; sent when the recipient is reachable | Recipient sees `Pending` |
| Accept | `JoinRequested`; the group appears after the join completes | Owner adds the member and sends the Welcome |
| Decline | `Declined` | Owner sees `Declined` |
| Remove member | MLS removal committed | Members catch up; the removed device receives a signed notice |
| Leave | Stops sending and syncing at once | Owner removes the member when reachable |
| Close | Group ends; pending invitations are cancelled | Members stop when they learn of it |
| Delete local | Local history and keys removed in steps | Nothing; send Leave first to depart |

- Invitation states: `Pending`, `JoinRequested`, `Joined`, `Declined`,
  `Expired`, `Cancelled`, `UnsupportedProfile`.
- A join that ends `Expired` or `Cancelled` leaves its local namespace,
  including the KeyPackage private key, until you call `DeleteLocal` for it
  with `OriginalScope::Unjoined`.
- Groups are `Active`, `Leaving`, `Removed` or `Closed`. Only an active group
  with another member can send.
- A new member sees only records sent after it joined.
- With `archive`, removed and closed groups stay readable until deleted.

## Maintenance

- `client.maintain(clock)` runs one bounded cleanup pass: expiry, retries of
  pending enrollment work, terminal notices, deletion. The hub calls it.
  Without the hub, call it periodically.
- Records expire 14 days after creation. Expiry never counts as a receipt.
- A pass reads the group's stored history only when something is due to
  expire. Receipt repair reads only the records whose receipt is still owed.
- After `StorageFull`, run maintenance and retry the same request.

## Run the network hub

`run_hub(HubConfig, stop)` runs enrollment and sync for every group of one
identity. Run it on a Tokio runtime with a Reticulum host you already own.

The host must register the two group destinations and pass events to two
ingress queues:

```rust
use std::time::Duration;
use prns_groups_reticulum::{destination_config, destination_for, enrollment, Ingress, Limits};

let limits = Limits {
    max_frame_bytes: 131_072,
    max_page_items: 8,
    max_peers: 7, // at least max_members - 1
    inbound_jobs: 16,
    exchange_timeout: Duration::from_secs(5),
};
let enrollment_limits = enrollment::Limits {
    max_frame_bytes: enrollment::MAX_FRAME_BYTES,
    inbound_jobs: 4,
    exchange_timeout: Duration::from_secs(5),
};
// In the HostConfig:
//   DestinationConfig::Single(destination_config(limits)?)
//   DestinationConfig::Single(enrollment::destination_config(enrollment_limits)?)
let (sync_ingress, sync_jobs) = Ingress::new(destination_for(identity)?, limits)?;
let (enroll_ingress, enroll_jobs) =
    enrollment::Ingress::new(enrollment::destination_for(identity)?, enrollment_limits)?;
// In the host's event callback, call sync_ingress.on_event_ref(&event)
// and enroll_ingress.on_event_ref(&event).
```

Then start the hub:

```rust
use prns_groups::{HubAnnouncements, HubConfig, HubDestination, HubHost, SyncPolicy};

let (stop_tx, stop) = tokio::sync::watch::channel(false);
let hub = tokio::spawn(prns_groups::run_hub(
    HubConfig {
        client: client.clone(),
        host: HubHost::Shared(host.client()),
        sync: HubDestination { destination: destination_for(identity)?, jobs: sync_jobs },
        enrollment: HubDestination {
            destination: enrollment::destination_for(identity)?,
            jobs: enroll_jobs,
        },
        limits,
        enrollment_limits,
        policy: SyncPolicy::default(),
        announcements: HubAnnouncements::Policy,
    },
    stop,
));
// Later: stop_tx.send(true); hub.await;
```

- `HubHost::Shared` uses the host's own identity. `HubHost::Scoped` uses one
  identity of a host shared by several identities; after stopping, the caller
  must drain the scope and storage before tearing the identity down.
- The stored identity must equal the host identity, or the hub returns
  `Configuration`. An invalid `SyncPolicy` also returns `Configuration`.
- `HubAnnouncements::Policy` announces both destinations every
  `policy.announce_interval_millis` (6 hours by default) plus up to 25% jitter.
  For live control, create `announce_control(Some(interval))`, keep the
  `AnnounceControl` and pass `HubAnnouncements::Controlled(requests)`.
  `AnnounceControl::announce()` asks for an announce now; all announces share a
  60-second cooldown.
- Stopping drops Links and pending network waits. It never cancels a storage
  job already queued.
- `test-support/src/wire/mod.rs` shows a complete host set-up.

For a fixed-membership group, the single-group runner
`run(client, network, jobs, RunnerOptions, clock, stop)` does the same for one
group. The development peer uses it.

## Diagnostics

Set `PRNS_GROUP_DIAGNOSTICS=1` before start-up, or call
`enable_metadata_diagnostics()`, then install a `log` logger for these targets:

| Target | Content | Budget per process |
| --- | --- | --- |
| `prns.groups.diagnostics` | Operation and error categories, frame lengths | 64 per event kind |
| `prns.groups.delivery` | Send results, pushes, record and receipt changes | 128 send results; 256 pushes; 256 receipt changes |
| `prns.groups.schedule` | Scheduling decisions | 1024 |

Some `prns.groups.diagnostics` lines to know:

- stage `sync_outcome`, category `unreadable` or `group_state_full`: a pull
  recorded envelopes this member can never read;
- categories `enrollment_store`, `enrollment_mls`, `enrollment_invalid_ticket`
  and `enrollment_invalid_policy`: an enrollment step failed in storage, in MLS,
  or on a stored ticket or member binding.

Logs never contain content, keys or raw identifiers. Group, record and peer
appear as tags salted per process. `metadata_schedule_snapshot()` returns the
last schedule event number and whether logging is still complete.

## Retained submissions

An embedding can store requests before running them, so it can report their
state after a restart. Select it at start-up with
`retained::initialize_in(transaction, identity, Limits)`, then use
`Client::submit`, `operation`, `operations` and `dismiss_operation`.
`LocalOwner` does not select it.
