# prns-groups-store

The transaction coordinator shared by the MLS adapter and the record service.
It puts MLS state, application facts, exact outgoing bytes and the operation
result into one atomic commit. `no_std` with `alloc`.

- `Coordinator::new(backend, limits)` wraps an `AtomicBackend`.
- `begin(operation, expected_revision)` returns cloneable `Transaction` handles
  that share read-your-writes state. `put` and `delete` coalesce by key.
- `commit` returns `Committed`, `NotCommitted`, `Rejected` or `Uncertain`. A
  backend error also counts as uncertain.
- After an uncertain commit, `recover(operation)` must give a definite answer
  before any new work runs.
- A committed operation ID is never applied twice. Retrying it returns the
  stored result.

An `AtomicBackend` must install every mutation together with the operation
receipt and the new revision, bound reads before allocating, and tell missing
recovery evidence apart from untrustworthy evidence.

`Limits` bound the number of mutations, key and value sizes and staged bytes.
Staged values are zeroised on replace, abort and completion. These are payload
bounds, not a heap bound.

The only backend in this repository is [redb](redb/README.md), which stores
plaintext. There is no flash backend.

```sh
cargo test --locked --manifest-path prns-groups/Cargo.toml -p prns-groups-store
```
