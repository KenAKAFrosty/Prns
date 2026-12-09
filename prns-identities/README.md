# prns-identities

`prns-identities` keeps several local Reticulum identities on one device and
takes each one through creation, enabling, pausing and retirement. Every step
is a recorded operation. After a crash or a lost reply, the caller repeats the
same request and gets the same result: never a second identity, never a
different key.

## Security limits

- Private keys are stored **in plain text**, one file per identity. Directories
  have mode `0700` and files `0600`. Files are opened with `O_NOFOLLOW` and their
  owner, mode and link count are checked on the open handle. This is not
  encryption, hardware-backed storage, or protection from another process
  running as the same user.
- Unix only: Linux, Android and Apple platforms. Elsewhere the store returns
  `Error::UnsupportedPlatform`. The directory must be on a local filesystem
  with atomic rename, file and directory sync, and advisory locks.
- One process owns a store at a time, through an advisory lock. The catalog has
  a checksum but no rollback protection: a valid older copy is accepted.
- Keys are exportable. Rust code can borrow a lease's `PrivateIdentityMaterial`.
  Identities on hardware tokens, as proposed in upstream issue #330, would need
  a signer that never exposes key bytes; that is not supported yet.
- Opening a catalog writes to it once. The write advances a session counter
  stored in the catalog, which makes earlier effect tickets stale and fences
  off any earlier owner of the same directory. Opening needs writable storage.
- Every format is version 1. Any other version is rejected; there is no migration.

## Why a catalog beside `IdentityVault`

`prns_core::identity::vault::IdentityVault` stores one secret per label, with
file, flash, OS keyring and Python-RNS-compatible backends. This crate needs a
catalog on top of key storage: lifecycle state for each identity, the services
each identity runs, and a journal that lets every creation and transition be
finished or recovered exactly once. Its key file records the operation that
created the key and the key's public hash, so recovery can tell a finished key
from a torn one and never publishes a different key for the same operation.

Proposed follow-up: store keys through an `IdentityVault` (for example the OS
keyring) and keep only references in the catalog. That needs a vault operation
that publishes a key under a reference atomically and reports whether an
interrupted attempt committed.

## Crates

| Crate | What it does | Builds for |
| --- | --- | --- |
| `prns-identities-core` | Lifecycle coordinator over a caller-supplied `Storage` and two caller-owned catalog buffers | `no_std`, no allocation |
| [`prns-identities-codec`](codec/README.md) | Bounded, versioned catalog encoding | `no_std`, no allocation |
| [`prns-identities-runtime`](runtime/README.md) | Resource budget, service activation and shutdown, announce scheduling | `no_std`, no allocation |
| `prns-identities` | Filesystem store and key files; `keys::KeyOwner` for one identity without a catalog | `std`, Unix |
| [`prns-identities-uniffi`](bindings/uniffi/README.md) | Swift and Kotlin bindings | `std`, Unix |

Features of `prns-identities`: `owner` adds the catalog owner and its async
client; `contact-card` signs [contact cards](../prns-contact-card/README.md)
with a stored identity; `uniffi-bindings` is for the bindings crate.

## Example

```rust
use prns_identities::creation::{CreateRequestId, NewIdentity};
use prns_identities::{IdentityStore, NewKey};
use prns_identities_core::{Catalog, Coordinator, Metadata, ServiceSet};

// Up to 4 identities, 8 retained operations and 2 services per identity.
let mut store = IdentityStore::<4, 8, 2>::create_new(&path)?;
let (mut working, mut staging) = (Catalog::unloaded(), Catalog::unloaded());
let mut coordinator = Coordinator::open(&mut store, &mut working, &mut staging)?;
// Save the request before calling. After any error, reopen and call again with it.
let request = CreateRequestId { scope: store.creation_scope(), nonce: saved_random_nonce };
let metadata = Metadata::new("Weather station", None)?;
let identity = NewIdentity { key: NewKey::Generate, metadata, services: ServiceSet::empty() };
let outcome = store.create_or_recover(&mut coordinator, request, identity)?;
```

A new identity is paused. Enabling, pausing, retiring and adding or removing a
service go through `Coordinator::prepare`, `reserve` and `begin`. The
coordinator then hands out effects (publish a key, initialize a service,
activate or quiesce an identity's services) that the caller runs and
acknowledges. A creation that stopped while waiting for its key can be dropped
with `IdentityStore::abandon_creation`.

## Catalog owner

With the `owner` feature, `owned::Owner` runs the store and coordinator on one
[`prns-storage`](../prns-storage/README.md) worker thread and serves
`api::IdentityCatalogClient`, an async client that can be cloned across tasks.
A `Driver` you supply activates and quiesces each identity's services. Opening
does not restart identities saved as enabled; call `IdentityClient::recover`
for each. `Owner::close` has no timeout.

`announces::FileAnnounceScheduler` keeps each identity's announce interval and
the shared announce cooldown in its own locked directory.
