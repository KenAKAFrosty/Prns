# Expo SDK (`personal-rns-expo`)

`personal-rns-expo` lets an Expo app run a PRNS node on Android and iOS: open a
host, attach TCP, Bluetooth or LAN interfaces, send commands and read events. It
wraps the Rust host through UniFFI. It is a source preview: you build the native
library from this repository and need a custom development build, not Expo Go.

Names: directory `prns-expo/`, npm package `personal-rns-expo`, CocoaPod
`PrnsHostExpo`, Gradle namespace `rs.reticulum.prns.expo`, Expo module
`PrnsHostPlatform`, Rust crates `prns-expo-image` (library `prns_host_mobile`)
and `prns-expo-android` (JNI adapter).

The SDK targets Expo 58, React Native 0.88 and React 19. It needs Android 10
(API 29) or later, because its foreground service starts with a typed
`connectedDevice` service, and iOS 17 or later. Configuration, commands, results
and events use the types from `personal-rns/contract`.

## Use it in your Expo app

1. Build the SDK and the core package from a clone of this repository. Use Node
   24.18.0, npm 11.16.0, Python 3.11+ and Rust 1.96.0. Android images need Java
   17, NDK 27.2.12479018 and `cargo-ndk` 4.1.2; iOS images need Xcode 27.1 and
   CocoaPods 1.16.2. On Linux, also install `libdbus-1-dev` and `pkg-config`.
   The pins are in
   [`tools/uniffi/react-native.json`](../tools/uniffi/react-native.json).

   ```sh
   npm --prefix prns-js ci --ignore-scripts && npm --prefix prns-js run build:code
   npm --prefix prns-expo ci --ignore-scripts && npm --prefix prns-expo run patch:runtime
   ./tools/prns run build.expo.android -- --targets arm64-v8a
   ./tools/prns run build.expo.ios -- --targets aarch64-apple-ios,aarch64-apple-ios-sim
   ./tools/prns run build.expo.package
   npm pack ./prns-js && npm pack ./prns-expo
   ```

2. In your app, install both archives, the exact UniFFI runtime peers and
   `patch-package`:

   ```sh
   npm install ./personal-rns-0.3.8.tgz ./personal-rns-expo-0.3.8.tgz \
     @ubjs/core@0.31.0-6 @ubjs/react-native@0.31.0-6
   npm install --save-dev patch-package@8.0.1
   ```

3. Apply the SDK's [runtime patch](#runtime-patch) on every install by adding a
   `postinstall` script to your app's `package.json`:

   ```json
   "postinstall": "patch-package --error-on-fail --patch-dir node_modules/personal-rns-expo/patches"
   ```

4. Set the platform floors and the [permissions](#permissions) for the
   transports you use, for example with `expo-build-properties` in `app.json`:

   ```json
   ["expo-build-properties", { "android": { "minSdkVersion": 29 }, "ios": { "deploymentTarget": "17.0" } }]
   ```

5. Build a development client with `npx expo run:android` or `npx expo run:ios`.

Then open a host:

```ts
import { balancedLimits, defaultStoragePath, openHost } from "personal-rns-expo";

const root = await defaultStoragePath();
const session = await openHost({
  identity: { tag: "LoadOrCreate", data: { path: `${root}/identity` } },
  persistence: { tag: "Directory", data: { path: `${root}/state` } },
  role: "Endpoint", destinations: [], requiredCapabilities: ["TcpClient"],
  limits: balancedLimits(),
});
await session.host.execute({
  tag: "AttachTcpClient",
  data: { target: "192.168.1.10:4242", bitrate: { tag: "Auto", data: undefined } },
});
const snapshot = await session.host.snapshot();
await session.stop();
```

[`example/`](example/README.md) is a complete app that does this.

## Sessions, clients and errors

`openHost` returns an `OwnedHostSession`, the only object that can stop the host.
Its `host` is a `HostClient` lease with commands, inspection, event streams and
resource uploads. `HostClient.release()` closes that lease's streams, uploads and
received resources and never stops the host. If a lease fails to close, it
still closes the others and then throws `ReleaseFailed`, with the first failure
as its `cause`. A native module that owns the session
can hand JavaScript a generated `HostClientHandle`; wrap it with `borrowHost`.

`stop()` and `close()` share one completion. A joined native shutdown failure
rejects with `BindingError.Backend` and still releases every lease;
`BindingError.OwnershipUnavailable` or a transport failure keeps ownership so
`stop()` can be retried. `execute` returns typed protocol outcomes, and Remote
Control exchanges use the generated `personal-rns/remote-control` types. The
wrapper's own failures are `PrnsExpoError` with a `kind`, for example
`ClientReleased`, `ResourceClosed` or `RuntimeUnpatched`.

## Events and resources

```ts
const abort = new AbortController();
for await (const event of session.host.applicationEvents({ signal: abort.signal })) {
  if (event.tag === "ResourceAvailable") event.data.resource.discard();
}
```

Each event lane has one consumer; a second `applicationEvents()` call throws.
Events are pulled one at a time from the native queue, so a slow loop applies
backpressure in Rust. Aborting the signal rejects the pending `next()` with
`AbortError`; `break` ends the loop. Both release the lane.

A received resource's bytes are already in native memory. Call `claim()` and read
the iterator (chunks of at most 64 KiB), or call `discard()` to free it unread.
The client does not keep resources alive: a resource the app drops without
discarding it is freed when the JavaScript collector reclaims it, so discard
resources you do not want to free that memory promptly. `HostClient.release()`
and `stop()` close every resource still alive. If `discard()`, `release()` or
`stop()` closes a resource whose read has not reached its end, the next `next()`
throws `PrnsExpoError` `ResourceClosed`, so a partial read is never reported as
complete. `beginResourceUpload` returns `writeChunk`, `finish` and `abort`.

## Permissions

The SDK's Android manifest requests only `INTERNET`, `ACCESS_NETWORK_STATE` and
`CHANGE_WIFI_MULTICAST_STATE`. Add what your app uses:

| Feature | Android | iOS `Info.plist` |
| --- | --- | --- |
| Bluetooth | `BLUETOOTH_SCAN`, `BLUETOOTH_CONNECT`, `BLUETOOTH_ADVERTISE` (API 31+); `BLUETOOTH`, `BLUETOOTH_ADMIN` and `ACCESS_FINE_LOCATION` (API 29–30) | `NSBluetoothAlwaysUsageDescription` |
| LAN discovery | `ACCESS_LOCAL_NETWORK` when targeting API 37+ | `NSLocalNetworkUsageDescription`, `NSBonjourServices` with `_reticulum._tcp` and `_reticulum._udp` |
| Background operation | `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_CONNECTED_DEVICE`, `POST_NOTIFICATIONS`, and your `PrnsForegroundService` subclass declared with `foregroundServiceType="connectedDevice"` | `UIBackgroundModes` with `bluetooth-central` and `bluetooth-peripheral` |

The app decides when to ask; `PrnsBluetoothEnvironment` and
`PrnsBluetoothPermission` only read state or make the request you trigger.

## Background ownership on Android

To keep a node running without React, subclass `PrnsForegroundService`, keep one
process-wide `PrnsForegroundRuntime`, and return a `PrnsRuntimeDelegate` from
`createDelegate()`. Android calls that factory before JavaScript starts,
including when it restores the service. The SDK owns admission, the serial
lifecycle executor, Bluetooth workers, drain order and the foreground
notification lifetime.

The delegate starts and stops the native owner asynchronously. Each entry point
returns promptly and calls its completion once:

- `start` completes with `PrnsRuntimeStart.Running(response)`,
  `TransportFailed(reason)` (the owner runs, but a transport did not attach; the
  request is rejected with `ERR_PRNS_TRANSPORT`) or `NotRunning(response, reason)`.
- `stop` completes with `PrnsRuntimeStop.Drained(response)` only after native work
  has fully drained, or `Draining`, which keeps the owner so Stop can be retried.

Native code reaches the host through the generated Kotlin bindings in
`android/generated`; `build.expo.android` writes them beside the image it builds
(and `build.expo.ios` writes the Swift ones in `ios/generated`), so they are not
tracked in git. State updates arrive as `PrnsRuntimeState` values, and Bluetooth
readiness as a `PrnsBluetoothAvailability`. Implement `PrnsBluetoothRuntimeDelegate` to replace
only the Bluetooth attachment instead of restarting the node. Keep identity
secrets in native storage, never in service intents or saved start input.

## Browser

`personal-rns-expo/browser` re-exports the existing `personal-rns/browser` host
for Expo web; the package root is native-only.

```ts
import { BrowserHost, persistentBrowser } from "personal-rns-expo/browser";
const outcome = await BrowserHost.create(persistentBrowser("my-node"));
```

## Runtime patch

The SDK needs exactly `@ubjs/core` and `@ubjs/react-native` `0.31.0-6` and ships
[`patches/@ubjs+react-native+0.31.0-6.patch`](patches/@ubjs+react-native+0.31.0-6.patch).
The patch makes native object and future cleanup run on the JavaScript thread and
stop after a reload destroys the runtime. It changes C++ and Kotlin sources and
the version metadata of the prebuilt Apple framework, not the binaries. Without it the bindings refuse to
load with `PrnsExpoError` kind `RuntimeUnpatched`. The patch modifies MPL-2.0
files, so it is itself MPL-2.0, unlike the rest of the SDK (MIT OR Apache-2.0).
The fix has not yet been offered upstream to `uniffi-bindgen-react-native`.

## Native compositions

An app with its own Rust services builds one aggregate image that contains the
host and its services. Write a provider file like
[`providers/default.json`](providers/default.json) that names the aggregate
crate. Generation stages a copy of the SDK in a disposable destination that
selects that image; build the image and compile the package there:

```sh
./tools/prns run repo.expo.generate -- --provider app/provider.json --destination app/target/host-sdk
./tools/prns run build.expo.android -- --provider app/provider.json --destination app/target/host-sdk --targets arm64-v8a
./tools/prns run build.expo.package -- --package app/target/host-sdk
```

The default package here is unchanged. Every consumer must install the same
staged package. Composition bindings that share the host's generated types
import them from `personal-rns-expo/bindings`, which checks the native image,
the runtime patch and the contracts before anything uses them.

## Development

| Task | What it does |
| --- | --- |
| `./tools/prns run repo.expo.verify` | Type-check, compile, run the JS tests with `node --test` and the tooling tests, check pinned inputs and the npm archive |
| `./tools/prns run repo.expo.check` | Check committed generated bindings against the pinned generator |
| `./tools/prns run repo.expo.generate` | Regenerate them |
| `./tools/prns run build.expo.apple-test` | Run the Swift helper tests (macOS) |
| `./tools/prns run build.expo.consumer -- --android` | Install the packed SDK in a detached Expo app, run the Kotlin unit tests and assemble a minified release |
| `./tools/prns run repo.expo.notices.check` | Check the SDK's notices for its selected image |

[`docs/qualification.md`](docs/qualification.md) lists the CI suites and what
must still be checked on phones.

## Known limitations

- Alpha quality. No Android or iOS device qualification has been run from this
  branch; CI compiles packed consumers only.
- `PrnsBluetoothLink.kt`, `PrnsBluetoothNative.kt`, `PrnsLanDiscovery.kt`,
  `PrnsLanNative.kt`, `AndroidDiscoveryVersionMetadata.kt`,
  `platform/android/src/bluetooth_jni.rs` and `lan_jni.rs` are forks of Hopspot's
  Android transport code, each marked with its source file. Fixes must be made in
  both places until they are extracted into `prns-host/platform/android`.
- The runtime patch is a fork of a prerelease upstream runtime.

## Licenses and attribution

The SDK is MIT OR Apache-2.0 except the runtime patch (MPL-2.0).
[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) lists every license in the
selected native image and the runtime peers, with source links and the full
patch text; `third-party-sources.json` records the exact inputs.
