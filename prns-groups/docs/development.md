# Group development

How to build and test `prns-groups`, which validation suites cover it, and the
development tools. Run every command from the repository root. Follow the
[contribution guide](../../CONTRIBUTING.md) and the
[verification ladder](../../docs/testing.md).

## Build and test

There are three Cargo workspaces:

| Workspace | Manifest | Contains |
| --- | --- | --- |
| Main | `prns-groups/Cargo.toml` | `prns-groups`, core, store, store/redb, service, profiles/text, transport/reticulum, test-support |
| MLS adapter | `prns-groups/security/mls-rs/Cargo.toml` | `prns-groups-mls`, with its own lockfile |
| Bindings | `prns-groups/bindings/uniffi/Cargo.toml` | `prns-groups-uniffi` |

```sh
cargo test --locked --manifest-path prns-groups/Cargo.toml --workspace \
  --features prns-groups-reticulum/contact-card,prns-groups/archive
cargo test --locked --manifest-path prns-groups/security/mls-rs/Cargo.toml
```

The integration tests in `prns-groups/tests/` run real Reticulum nodes over an
in-memory wire from `test-support`. They need no network access.

## Validation suites

Run a suite with
`python3 validation/run.py run --suite ID --platform current`.
They are defined in `validation/manifest.toml`.

| Suite | Checks |
| --- | --- |
| `group-communication-tests` | The main workspace tests, as above |
| `group-communication-clippy` | Clippy on the main workspace with `headless`, `dev-fixtures`, `contact-card` and `archive` |
| `group-mls-adapter-tests` | MLS adapter tests |
| `group-mls-adapter-clippy` | Clippy on the MLS adapter |
| `group-mls-adapter-portable-thumb` | MLS adapter builds for `thumbv7em-none-eabihf` |
| `group-mls-adapter-portable-riscv` | MLS adapter builds for `riscv32imac-unknown-none-elf` |
| `group-local-consumer` | `prns-groups/tests/check-local-consumer.py`: a consumer without network features |
| `group-headless-process` | The `headless_process` test: three development peers over TCP |
| `group-native-bindings` | `bindings/uniffi/tests/check_profile.py` |
| `group-native-bindings-swift`, `-kotlin` | Swift and Kotlin binding checks (macOS) |

The portable builds are compile-only. They set
`RUSTFLAGS=--cfg getrandom_backend="unsupported"`, so the result cannot run MLS.

## Workload measurements

These opt-in tasks run real enrollment and queries with optimised test builds.
They are not part of any CI tier.

```sh
./tools/prns run build.groups.scale.members8 -- --output validation-artifacts/group-scale/members8-run
```

| Task | Workload |
| --- | --- |
| `build.groups.scale.members8`, `members16`, `members32` | Enrollment and idle queries at that size |
| `build.groups.scale.members16-strict` | As `members16`, without the validation cache |
| `build.groups.scale.network8` | Eight members, messages and receipts over four Links |
| `build.groups.scale.management8` | Remove, Leave, Close and reopen with eight members |
| `build.groups.scale.catalog` | 1000 one-member groups, paging and reopen |
| `build.groups.scale.members` | 256 memberships |

Each needs a fresh `--output` directory, `/usr/bin/time`, and 5 GiB of free
space. Representative cases stop after 300 s; `--max-runtime-seconds` changes
that. Results are host timings and memory, not device measurements.

## Example

`examples/telemetry.rs` publishes a sensor reading as a generic record,
reads it from the change feed on a second endpoint and waits for its receipt.
Its view helper is `test-support/src/telemetry.rs`.

```sh
cargo run --locked --manifest-path prns-groups/Cargo.toml -p prns-groups --example telemetry
```

## Development tools

Both tools need the `dev-fixtures` feature. They use fixed membership created by
a trusted dealer: one machine generates every member's private MLS state. Use
them only for tests.

### Fixture generator

```sh
cargo run --locked --manifest-path prns-groups/Cargo.toml -p prns-groups \
  --features dev-fixtures --bin dev-group-fixture -- NEW_DIR "Test group" ID_HEX ID_HEX
```

- Pass 2–8 Reticulum identity hashes (32 hex characters each).
- It writes `member-1.json`, `member-2.json` and so on, in argument order, with
  mode 0600 in a new 0700 directory.
- Each file holds one member's private MLS state in plaintext. Install each on
  exactly one endpoint. Copying or restoring one reuses MLS ratchet state.

### Headless development peer

`dev-group-peer` runs one fixed-membership member over Reticulum TCP.

```sh
cargo run --locked --manifest-path prns-groups/Cargo.toml -p prns-groups \
  --features headless,dev-fixtures --bin dev-group-peer -- init ROOT
cargo run --locked --manifest-path prns-groups/Cargo.toml -p prns-groups \
  --features headless,dev-fixtures --bin dev-group-peer -- run ROOT --listen 0.0.0.0:4242
```

- `init ROOT` creates the root with an identity and prints the identity and
  destination as JSON. Later calls print the same identity.
- Generate fixtures with that identity, then copy this peer's fixture to
  `ROOT/group-fixture.json`.
- `run ROOT --listen ADDR` serves TCP and enables Reticulum transport;
  `run ROOT --connect HOST:PORT` connects to another peer. `--poll-ms` sets the
  poll interval, 100–60000 (default 15000).
- `ROOT` holds `identity`, `group-fixture.json`, `application.redb` and
  `network/`. Directories must be 0700 and files 0600; the peer never changes
  permissions.

The peer reads one JSON command per line on stdin (at most 16 KiB) and writes
JSON events to stdout:

```json
{"op":"status"}
{"op":"request_id"}
{"op":"send","request_id":"<hex from request_id>","text":"Hello"}
{"op":"history","before":null,"limit":50}
{"op":"stop"}
```

- Get a fresh `request_id` for each new message. Resending the same ID and text
  returns the original record ID; different text under the same ID is a
  conflict.
- `history` pages with the returned `next_before`, even after an empty page.
  It reports `received_count` and `recipient_count`.
- `stop` or end of input stops sync, the host and the storage worker in order.
