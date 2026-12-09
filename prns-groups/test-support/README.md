# prns-groups-test-support

Shared fixtures for the `prns-groups` integration tests, the telemetry example
and the transport tests. Not published. The helpers panic on failure, because a
fixture that cannot be built is a broken test.

- `wire` starts 4 real Reticulum hosts (`PEERS`) joined by an in-memory
  interface. Every byte still goes through path discovery, Links and Resources.
  - `Nodes::open()` uses each host's own identity. `Nodes::open_scoped()` gives
    the group destinations a separate identity on the host.
    `open_scoped_with_limits` sets other limits.
  - `Nodes` holds each host's `Network`, enrollment network and job queues.
    `state.set_online(peer, false)` cuts a peer off. The counters in `state`
    record announces, path responses, Resources and frames.
  - `endpoint(peer)`, `limits()` and `enrollment_limits()` give the fixed values
    every fixture uses.
  - At most 2 sets of nodes run at once in one test process.
- `harness` (feature `client`) runs a `Client` on a thread over a redb file
  loaded from a development fixture, with a fixed clock (`NOW`). It has helpers
  to build text publish requests.
- `telemetry` (feature `client`) is the 8-byte reading format and bounded view
  used by `examples/telemetry.rs`.

Transport tests leave `client` off so they do not build `prns-groups`.
