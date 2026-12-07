# prns-service-runtime

Runs the identity catalog ([`prns-identities`](../prns-identities/README.md))
and the group service ([`prns-groups`](../prns-groups/README.md)) together: one
storage worker, one redb file per identity, and every group operation checked
against that identity's current state. It also starts and stops the host they
use, and can restart networking without closing local data. Use either crate
alone if you need only one; neither depends on the other.

| You want | Use |
|---|---|
| Local identities and group history, no network | `ServiceRuntime::open(path, mode, Networking::Offline, options)` |
| The same, with a host the runtime starts | `Networking::Start(NetworkStart { host, embedding })`, or `start_networking` later |
| Swift or Kotlin | [`bindings/uniffi`](bindings/uniffi/README.md) |

| Feature | Adds |
|---|---|
| `archive` | `GroupArchive`: durable group history for newly initialized group services |
| `contact-card` | a signed contact card in each identity's enrollment announce |
| `connections` | `SavedConnections`: saved connection profiles bound to every host the runtime starts |

## Lifecycle

```rust,no_run
use prns_service_runtime::{
    HostConfig, HostEmbedding, NetworkStart, Networking, OpenMode, RuntimeOptions, ServiceRuntime,
};

async fn lifecycle(
    path: &std::path::Path,
    options: RuntimeOptions,
    host: impl Fn() -> HostConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let start = |host| NetworkStart { host, embedding: HostEmbedding::default() };
    // Checks the options, then opens local data on the runtime's own thread.
    let runtime =
        ServiceRuntime::open(path, OpenMode::OpenExisting, Networking::Start(start(host())), options)?;
    runtime.ready().await?; // local data is open
    runtime.network_ready().await?; // the host runs and the group service is attached
    for record in runtime.identities()?.identities().await? {
        let _groups = runtime.groups(record.reference())?; // works offline too
    }
    runtime.stop_networking()?.wait().await?; // the host stopped; local data is still open
    runtime.start_networking(start(host()))?.wait().await?; // a new host generation
    runtime.close().wait().await?; // jobs drained, host stopped, files released
    Ok(())
}
```

The runtime needs no async runtime from the caller; any executor can poll its
futures. Dropping a future it returns cancels nothing.

## Terms

- **Local data**: the identity catalog and each identity's group store, in the
  directory passed to `open`. Its state is `RuntimeStatus::local`.
- **Storage worker**: the one thread that runs every identity and group job.
  `close` lets it finish the jobs it accepted before the host stops.
- **Network generation**: the number of a host the runtime started. Each start
  gets the next one; it restarts at 1 when the runtime opens again.
- **Embedding**: how the host is wired into the platform (`HostEmbedding`). The
  runtime takes the host's application-event stream for the group endpoints;
  a callback in `embedding.on_event` still sees every event after the runtime,
  but the host queues no application events for other readers.
- **Group service**: `GROUP_SERVICE`, the identity catalog's entry for groups.
  Group operations that change state need the identity to carry it
  (`TransitionTarget::AddService(GROUP_SERVICE)`) and to be enabled.
- **Identity diagnostic**: the latest failure the identity catalog recorded.
  It can be older than the current state.

## When something fails

`status()` reports local data and networking separately, and local data stays
usable in every network state.

- **A network start fails** (`NetworkStatus::Failed`): no host is running. Call
  `start_networking` again with a fresh `NetworkStart`.
- **A host cannot be released** (`NetworkStatus::Unresolved`): with
  `CleanupRetry::Available`, call `stop_networking` again. With `Abandoned`,
  the host may still run and nothing the runtime holds can stop it.
- **`close` returns `CleanupFailed`**: call `close` again to retry.
- **`close` returns `CleanupAbandoned`**: no retry can make progress. The
  runtime cannot show that its files and host were released, so do not open
  the directory again in this process. Ending the process releases them.
  This happens after a panic in the runtime, when the storage worker failed
  to close, or when the host could not be shown to have stopped.

The close result is what closing produced. A failure from before the close,
such as a failed open, stays in `status()`.

## Limits

One runtime holds at most `MAX_IDENTITIES` (4) identities. Every other limit
is a field of `RuntimeOptions`, checked before the runtime touches the
filesystem.

## Checks

```sh
python3 validation/run.py run --suite service-runtime-tests --suite service-runtime-clippy
```

The identity store relies on Unix file ownership and permissions, so the test
suites are registered for Linux, where CI runs them. On macOS, run
`cargo test --all-targets --all-features` in this directory.
