# LXMF for Prns

[LXMF](https://github.com/markqvist/LXMF) is the message format of Sideband,
Columba, NomadNet and MeshChat. `prns-lxmf` lets a Prns application send and
receive LXMF messages, so it can exchange messages with people who use those
apps.

This directory is a Cargo workspace with two crates:

| Crate | What it does |
| --- | --- |
| `prns-lxmf-wire` (`wire/`) | Parses, verifies and composes LXMF messages and delivery announces. `no_std`, no allocation, no networking. |
| `prns-lxmf` (`service/`) | Sends and receives direct text messages through a Prns node, and keeps a list of LXMF peers. Keeps messages in a bounded in-memory history, or with `redb-mailbox` in the application's `redb` database. Needs Tokio. |

## What works

| LXMF feature | Status |
| --- | --- |
| Messages | Parses what Python LXMF 1.1.0 accepts, except the [documented deviations](wire/PROVENANCE.md#deviations-from-python-lxmf). Composes unstamped messages that fit one Link packet (title plus content of about 300 bytes). |
| Signatures | Verified against the sender's announced public key. Composing takes a caller-supplied Ed25519 signer. |
| Stamps and tickets | Checked against the receiver's policy. Not generated, so the service will not send to a recipient that requires a stamp. |
| Delivery announce | Reads every form Python reads. Writes `[name, nil, []]`: no stamp cost and no compression. |
| Delivery choice | Python's thresholds between a single packet, a Link packet and a Resource. |
| Sending | Direct delivery over a Link, one Link packet per message. With the durable mailbox, queued messages are sent again after a restart. |
| Receiving | Direct delivery over a Link, and opportunistic delivery. |
| Fields (attachments, replies, reactions) | Kept in the exact wire bytes of a received message. Not sent. |
| Resources, propagation nodes, paper messages | Not supported. |

## Terms

- **`lxmf.delivery` destination**: the Reticulum destination a person receives
  LXMF messages on. Its 16-byte hash is their LXMF address.
- **Direct delivery**: the sender opens a Reticulum Link to the recipient and
  sends the message over it. A message larger than one Link packet travels as a
  Reticulum Resource.
- **Opportunistic delivery**: the sender sends one encrypted packet to the
  recipient's destination, without a Link. The packet omits the destination
  hash.
- **Stamp**: an optional fifth payload item. A recipient can require a
  proof-of-work stamp of a given cost, or a stamp derived from a ticket it gave
  the sender earlier.
- **Peer**: a destination heard announcing `lxmf.delivery`.
- **Verified**: the message signature matched the sender's public key. A
  message whose sender the node has never heard is kept as **source unknown**.
- **Local record ID**: the service's number for one message in its history or
  mailbox.

## Reading a message with the wire crate

Read a message that arrived as Link DATA on the local `lxmf.delivery`
destination. The sender's public key comes from its announce.

```rust
use prns_lxmf_wire::{CarrierIngress, MessageView, StampPolicy, WireLimits};

const LIMITS: WireLimits = WireLimits {
    max_wire_bytes: 431,
    max_value_bytes: 431,
    max_container_items: 64,
    max_total_values: 256,
    max_scan_steps: 4_096,
    max_nesting_depth: 8,
};

fn read(
    local: &[u8; 16],
    packet: &[u8],
    sender_public_key: &[u8; 64],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let message = MessageView::parse_ingress(
        CarrierIngress::LinkDataContextNone {
            expected_destination: local,
            payload: packet,
        },
        LIMITS,
    )?;
    let sender = message.bind_source_identity(sender_public_key)?;
    let accepted = message
        .verify_signature(&sender)?
        .apply_stamp_policy(StampPolicy::NotRequired)?;
    Ok(accepted.message().payload().content().as_bytes().to_vec())
}
```

## The direct service

`DirectLxmfService` sends a text message to a peer over a Link and waits for the
recipient's proof. It receives messages over Links and single packets, checks
each signature, and keeps sent and received messages in a bounded history read
with `snapshot()`. `subscribe()` wakes on every change.

| Feature | Adds |
| --- | --- |
| none | The service over your own `DirectNetwork` implementation. |
| `tokio-host` | `PrnsDirectNetwork`, which runs the service on a `prns-host-runtime` session, and the `prepare_*_lxmf_destination` helpers. |
| `redb-mailbox` | [`DurableLxmfService`](#the-durable-mailbox), which keeps messages in the application's `redb` database. |

Use `PrnsDirectNetwork::new(host)` with an unrestricted `HostClient`. Use
`PrnsDirectNetwork::scoped(scope)` when the host can switch identities: Links
then belong to the `HostServiceScope` and are closed when it is fenced.

```rust
let (identity, destination) = prepare_local_lxmf_destination(secret, "Ann")?;
let (pending, callbacks) = DirectLxmfService::prepare(identity, limits)?;
// Add `destination` to HostConfig::destinations. In HostEmbedding, pass every
// event to callbacks.on_prns_event and set accepted_announces to
// callbacks.authenticated_announce_observer().
let service = pending.start(Arc::new(PrnsDirectNetwork::new(host)))?;
service.announce().await?;
let outcome = service
    .send_direct_text(DirectText {
        destination: peer,
        timestamp_unix_ms: now,
        title: b"",
        content: b"hello",
    })
    .await;
let history = service.snapshot().await.messages;
```

`examples/live_tcp_peer.rs` is the complete version.

### Sending

`DirectLimits` has two parts: `HistoryLimits` bound what the history keeps, and
`DeliveryLimits` bound how messages are sent.

- One Link per peer is reused for later messages. It is closed after
  `link_idle_timeout` without use, on `stop`, or to make room when
  `max_open_links` are open (the least recently used idle Link goes first).
  `max_open_links` must be at least `max_active_sends`, so every send in
  flight can hold a Link.
- A message gets up to `delivery_attempts` attempts, `delivery_retry_wait`
  apart. No route, a failed Link, a missing proof and a busy host are retried
  with the same wire bytes. A host refusal or a stopped node is final. A reused
  Link that has gone stale is replaced within the same attempt.
- `PYTHON_DELIVERY_ATTEMPTS` (5), `PYTHON_DELIVERY_RETRY_WAIT` (10 s) and
  `PYTHON_LINK_IDLE_TIMEOUT` (10 min) are Python LXMF's values.
- A message larger than one Link packet is refused with
  `SendRefusal::NeedsResource` and is not stored.

| `LxmfDelivery` | Python `LXMessage` state |
| --- | --- |
| `Queued` | `OUTBOUND`, in the durable mailbox only. |
| `Sending` | `OUTBOUND`, `SENDING` |
| `Delivered` | `DELIVERED`: the recipient proved the Link packet. |
| `Failed(_)` | `FAILED` |
| `Cancelled` | `CANCELLED`, in the durable mailbox only. |
| `Received(_)` | No state; Python keeps inbound messages separately. |

There is no `REJECTED`: the service refuses stamp-requiring recipients before
storing anything.

### Receiving

- A message whose signature does not match the sender's known key is dropped.
  A message from an unknown sender is kept as source unknown, under its own
  `max_unverified_inbound_messages` quota, and replaced when a verified copy
  arrives.
- Stamps are accepted and not required.
- A message ID is stored once. A deleted message stays deleted if it is
  delivered again; the service remembers up to `max_inbound_messages` deleted
  IDs.
- Every dropped message is counted by reason in `snapshot().health.rejections`.
- Prns proves a Link packet before it reaches the service. When the inbound
  lane (64 messages) is full, a proven message is dropped and counted as
  `LaneFull`, and the sender sees it as delivered. A full announce lane drops
  the announce and counts it in `health.dropped_announces`. Either marks the
  service `Degraded` until both lanes have room.

### Peers

Every authenticated `lxmf.delivery` announce creates a peer, with its display
name and stamp cost when the announce has them. `Diagnostic::AnnounceHeard`
events also create peers once the host knows the sender's key. The list keeps
up to 256 peers for up to 24 hours. `clear_discovered_peers` hides them from
`snapshot()` but keeps them as recipients.

A recipient that is not in the list is resolved from the key the node already
holds, without waiting for an announce; its stamp cost is then unknown and the
message is sent unstamped. Only when the node has no key does the service
request a path and wait up to 15 seconds for the announce. A path request always
goes out on the network, even when the path is known.

### Prns dependencies

The service needs these items from the shared host work (#320):

- `prns_host_runtime::owner::{HostClient, SessionError}` and
  `HostClient::protocol_operation`;
- `prns_host_runtime::service_scope::{HostServiceScope, HostServiceScopeError}`;
- `prns_host_runtime::AuthenticatedAnnounce` and the
  `HostEmbedding::accepted_announces` observer;
- `LinkDelivery::local_destination` in `prns-core`.

The first three are behind `tokio-host`. When the engine retains announce app
data (#313), recipient display names and stamp costs should come from it, and
the peer list should stay a discovery list. The durable mailbox needs nothing
more from Prns.

## The durable mailbox

With `redb-mailbox`, `DurableLxmfService` keeps messages in the application's
own `redb` database. `send_direct_text` returns once the message is stored as
`Queued`. A background queue sends it and records `Delivered` or `Failed`.
Messages still queued when the service stops, or when the process dies, are sent
by the next service started on the same database.

The crate never opens the database. The application:

1. calls `initialize_mailbox(&write, limits)` in the transaction that first
   creates its database;
2. implements `MailboxSubmitter`, which hands each `MailboxRequest` to whatever
   owns the database and runs `execute_mailbox_request` there;
3. starts the service with that submitter.

```rust
struct Mailbox(redb::Database);

impl MailboxSubmitter for Mailbox {
    fn submit(&self, request: MailboxRequest) -> MailboxFuture<'_> {
        // An application with a database thread sends the request there.
        Box::pin(async move { execute_mailbox_request(&self.0, request) })
    }
}

let (pending, callbacks) = DurableLxmfService::prepare(identity, delivery_limits)?;
// Install `callbacks` in the host as for the direct service.
let service = pending.start(network, Arc::new(Mailbox(database))).await?;
let outcome = service.send_direct_text(text).await;
let newest = service
    .messages(MailboxQuery {
        direction: None,
        peer: None,
        before: None,
        limit: 50,
    })
    .await?;
```

### Quotas

`MailboxLimits` are stored when the mailbox is created, and later starts use
the stored values. Sent and received messages have separate record quotas, so
peers cannot use up the space for messages this node sends. Received messages
from unknown senders have a third, smaller quota. When a quota is full,
`send_direct_text` returns `Mailbox(Capacity(_))` and a received message is
counted in `health().rejections`. `delete_message` and `prune_messages` free
space. `max_page_rows` caps each page of `messages`, `conversations` and the
send queue.

There is no byte quota: a record is at most 12 bytes of metadata plus one Link
packet of LXMF (431 bytes), so the record quotas bound the size.

### Sending, retrying and cancelling

- At most `max_active_sends` queued messages are sent at once, oldest first.
  The queue wakes when a message is queued or a send finishes. It does not poll.
- A send makes up to `delivery_attempts` attempts, as in the direct service.
  `retry_message` queues a failed message again with the same wire bytes. Each
  retry, and each start of the service, begins a new attempt generation, so a
  late result from an earlier attempt is ignored.
- `cancel_message` marks a queued message `Cancelled` and stops its send. A
  packet already sent may still arrive. Once it returns `Cancelled`, the
  message is not sent again. If the message was delivered first, it returns
  `NotQueued`.
- A queued message cannot be deleted or pruned. Cancel it first.
- `messages` reports a queued message whose send is in progress as `Sending`.
- If the node stops during a send, the message stays queued and the service
  marks itself stopped.
- The mailbox keeps the last state of each message. It does not keep delivery
  times, round-trip times or failed-attempt counts.

### Receiving into the mailbox

Received messages are checked as in the direct service. Prns proves a Link
packet when it delivers it, before the service stores the message. A busy or
failing mailbox is therefore tried 8 times, about 3 seconds in all, before the
message is counted as `MailboxUnavailable`. Messages are stored one at a time,
in arrival order, by a task of their own, so a slow mailbox does not hold up
announces and Links. Up to 32 messages wait for it; past that, a message is
dropped and counted as `MailboxBacklogFull`. Messages still waiting when the
service stops are counted as `MailboxUnavailable`. Deleted message IDs are
remembered, up to `max_inbound_records` of them, so a deleted message stays
deleted when it is delivered again.

### Format 1

The mailbox uses the tables `prns_lxmf_meta_v1`, `prns_lxmf_records_v1`,
`prns_lxmf_inbound_ids_v1`, `prns_lxmf_deleted_inbound_v1` and
`prns_lxmf_queued_v1`. A record is 12 bytes of metadata followed by the exact
LXMF wire; addresses, title, content, timestamp and message ID are read from the
wire. [`service/src/mailbox/format.rs`](service/src/mailbox/format.rs) defines
the layout. `validate_mailbox` checks every record, index and counter.

A database with any other format number is refused with
`MailboxCorruption::UnsupportedFormat`. There is no migration yet. Format 2
should add `_v2` tables, copy every record into them and delete the `_v1`
tables in one write transaction, so that a crash leaves one complete format.

## Tests

```console
cargo test --locked --manifest-path prns-lxmf/Cargo.toml --workspace --all-features
python3 validation/run.py run --suite interop-lxmf-direct
```

The interop suite exchanges one message each way with stock Python LXMF; run
`python3 validation/run.py prepare-oracles` first. The tests check every
message in the Python LXMF 1.1.0 vectors. Fuzz targets `lxmf_message_parse`,
`lxmf_announce_parse` and `lxmf_msgpack_validate` live in `validation/fuzz`. [`wire/PROVENANCE.md`](wire/PROVENANCE.md) records where the
code and vectors come from.
