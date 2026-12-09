# prns-service-runtime bindings

Swift and Kotlin bindings for [`prns-service-runtime`](../../README.md). They
open the runtime, report its status, and hand out the identity, group and host
clients that `prns-identities`, `prns-groups` and `prns-host` already export.
Those clients keep their own methods and errors.

The `image` crate builds the library that Swift and Kotlin load. Its features
are `archive`, `text`, `contact-card` and `connections`, all off by default.

## Lifecycle

```swift
let start = try ServiceNetworkStart(host: hostConfig)        // checks the host input
let runtime = try ServiceRuntime.open(path: path, mode: .createNew,
    networking: .start(start: start), options: options)      // checks the options
try await runtime.ready()                                    // local data is open
let generation = try await runtime.networkReady()            // the host is attached
let groups = try runtime.groups(identity: reference)
try await runtime.stopNetworking().wait()                    // local data stays open
try await runtime.startNetworking(start: try ServiceNetworkStart(host: hostConfig)).wait()
try await runtime.shutdown().wait()
```

| Method | Waits for | Does not mean |
|---|---|---|
| `ServiceRuntime.open` | the options check and the runtime's thread starting | that local data opened; that is `ready()` |
| `ready()` | local data to open, or to fail | that any identity is active or that networking started |
| `networkReady()` | a starting host to finish starting | that a peer is reachable; it fails at once when networking is off |
| `startNetworking(start:)` | nothing; the returned change's `wait()` waits for the host to be attached | that identities have activated |
| `stopNetworking()` | nothing; the change's `wait()` waits for the host to stop | that local data closed |
| `shutdown()` | nothing; the returned handle's `wait()` waits for the close | that earlier failures went away; they stay in `status()` |
| `status()` | nothing; it is a snapshot | that the latest identity diagnostic is current |

An identity's group operations that change state need the group service:
`addService(groupService())` on the identity, then `enable`.

A `ServiceNetworkStart` is used once. The runtime takes it the first time it is
passed to `open` or `startNetworking`, even when it refuses the call.

Releasing the last reference to a `ServiceRuntime` asks it to close, as
`shutdown()` does, without waiting. Releasing a close or network-change handle
cancels nothing.

## Errors

Runtime methods throw `ServiceRuntimeError`. Its causes are typed enums;
causes with no portable type carry a `detail` text of at most 1024 bytes.

Two methods take input whose own checks report their own error type, so they
report everything else in that type too:

- `ServiceNetworkStart(host:)` throws the host's `BindingError`. It only checks
  the host input.
- `groups(identity:)` and `announcements(identity:)` throw `IdentityApiError`.
  An unavailable runtime is `Runtime(storageNotReady)` while local data is
  opening or after it failed to open, `Closing` while closing, and
  `Submission(closed)` once closed. `status()` has the cause.

After `CleanupFailed`, calling `shutdown()` again retries. After
`CleanupAbandoned`, no retry can make progress: do not open the directory
again in this process; ending the process releases what the runtime held.

## Checks

On macOS with the Xcode command-line tools:

```sh
python3 validation/run.py run --suite service-runtime-bindings-swift
python3 validation/run.py run --suite service-runtime-bindings-connections-swift
```

Each builds the image, generates Swift, checks the exported functions and the
image's dependency graph, and runs a Swift program against it. The first
covers checked input, a networking restart, the identity and group clients,
shutdown, reopening and release. The second covers saved connections across
network restarts and shutdown. The Kotlin bindings are generated from the same
image but have no consumer check yet.
