# prns-groups-mls

The MLS adapter. It runs one `mls-rs` 0.57 operation at a time inside a
[store](../../store/README.md) transaction, so MLS state, application facts and
the exact output commit together. `no_std` with `alloc`; a separate workspace.

- **Profile.** Ciphersuite 0x0001 only (X25519, AES-128-GCM, SHA-256, Ed25519),
  Basic credentials, encrypted handshake messages, no padding. Commits created
  here carry an update path. External commits are disabled.
- **Policy.** `Policy::new` fixes a roster. `Policy::owner_managed` lets only the
  owner commit, one Add or one Remove at a time, and refuses every member
  proposal. `compose_with_roster` aborts unless the MLS tree after the
  operation equals the owner-signed roster, which `verify_enrollment` checks.
- **Operations.** `create`, `key_package`, `add`, `join`, `send`, `receive_with`,
  `remove`, `rekey`, `propose_update`, and `compose` for application staging.
  Publish only a `Committed` result. After an uncertain commit, `recover`, then
  `retry(operation)` returns the stored bytes without encrypting again.
- **Receive.** A failed authentication discards the attempt. A rejected message
  commits the used key and the rejection. In `compose`, an application message
  this member can never read commits `Event::Unreadable` and changes no state.
- **Epochs.** By default up to 4 prior epochs are kept for 14 days. A Remove
  deletes them. `Command::Retire` deletes all MLS state when a group closes.
- **Limits.** Stored with the state; a reopen may raise them, and a lower value
  fails with `LimitReduced`. They bound sizes, not every `mls-rs` allocation.

See [security](../../docs/security.md) and [limits](../../docs/limits.md).

```sh
cargo test --locked --manifest-path prns-groups/security/mls-rs/Cargo.toml
```
