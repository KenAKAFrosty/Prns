# prns-groups-store-redb

The redb 4.2.0 backend for the [transaction coordinator](../README.md). It stores
group state in a database the application already owns. **Nothing is
encrypted.**

```rust
use prns_groups_store::Coordinator;
use prns_groups_store_redb::RedbStoreOwner;

let mut owner = RedbStoreOwner::new(&database);
owner.initialize(namespace, incarnation, limits)?; // once, for a new namespace
let backend = owner.open(namespace, incarnation, limits)?;
let coordinator = Coordinator::new(backend, limits.transaction_limits()?)?;
```

- Create exactly one `RedbStoreOwner` per database, and do not write its tables
  directly. Other application tables stay usable.
- Each namespace has three tables and is bound to one `StoreIncarnation` and one
  set of `RedbLimits`. Opening needs exactly the stored values; there is no
  migration.
- Every commit is one redb transaction with `Durability::Immediate`.
- `reserve_capacity(RedbReserve)` keeps part of the budget for removals and
  closing, so ordinary writes cannot use it up.
- `delete(namespace, incarnation, limits)` drops the three tables in one
  transaction. Deletion is logical; old pages and backups keep the data.
- `ValidationCache` keeps validated namespace headers so later opens skip the
  full scan.
- There is no rollback detection and no file-level encryption.
- `prns-groups` sets the default limits; see [limits](../../docs/limits.md).
