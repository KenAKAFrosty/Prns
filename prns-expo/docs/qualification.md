# SDK qualification

Qualify the default `prns_host_mobile` image independently of application
compositions. A source check, a detached package build and an installed phone
build establish different things; record the source commit, selected provider,
artifact hashes, device and OS, and commands with each result.

## Source and package checks

Build the native images as in the [SDK guide](../README.md#use-it-in-your-expo-app),
then run the suites from the [validation registry](../../validation/manifest.toml)
with `python3 validation/run.py run --suite <suite>`:

| Area | Suite | Task |
| --- | --- | --- |
| Wrapper, tooling and archive inputs | `expo-sdk` | `repo.expo.verify` |
| Generated bindings | `expo-generated` | `repo.expo.check` |
| Native attribution and runtime source custody | `expo-notices` | `repo.expo.notices.check` |
| Swift helpers | `expo-apple-platform` | `build.expo.apple-test` |
| Android image | `expo-android-image` | `build.expo.android -- --targets arm64-v8a` |
| Packed Android consumer | `expo-android-consumer` | `build.expo.consumer -- --android --keep` |
| Simulator image | `expo-apple-image` | `build.expo.ios -- --sim-only --targets aarch64-apple-ios-sim` |
| npm archive contents | `expo-mobile-archive` | `build.expo.consumer -- --pack-only --require-ios --keep` |
| Packed iOS consumer | `expo-apple-consumer` | `build.expo.consumer -- --ios --require-ios --keep` |

The host lifecycle the SDK wraps is covered by `host-native-session`,
`host-uniffi-session` and `host-uniffi-conformance`.

The Android consumer installs the packed SDK in a detached Expo app, runs the
SDK's Kotlin unit tests against the packed module and assembles a minified
release; test sources stay outside the shipped archive. Consumer checks need
matching built images and platform toolchains. Keep their receipts and logs with
CI or release artifacts, outside the source tree. A simulator-only framework
qualifies simulator packaging; a detached consumer build does not qualify an
installed APK or iOS device build.

## Phone acceptance

Use the standalone example and confirm that it selects `prns_host_mobile`. On
Android and iOS, verify:

- Exact `bigint` revisions, one consumer per event lane, and cancellation while
  a reader is waiting.
- Client release without stopping the host, repeated owner stop, and reopening
  the same persisted identity.
- A Hermes reload with a pending diagnostic reader, followed by reopening the
  host and reclaiming both event streams.
- A standalone release build that starts with Metro stopped, and a signed
  upgrade that keeps its state.
- Two endpoints exchanging announcements, encrypted Link traffic and exact-byte
  replies. A reply can arrive while the sender reports `DeliveryTimedOut`,
  because the Link initiator does not send an automatic packet proof.

A JavaScript-owned session restarts after a reload. A native owner that survives
reloads needs its own composition and recovery tests. Exercise permission
changes, radio transitions, background operation and OS restoration separately;
a foreground demonstration does not qualify those paths.

## Application compositions and distribution

Generate each composition into its own destination and install that same SDK
copy in every consumer. App builds must leave the tracked default outputs
unchanged. Qualify application services and native-owner continuity against the
app's own binary.

The SDK is a source preview. Its runtime peers use exact public npm versions,
and the app applies the SDK's [runtime patch](../README.md#runtime-patch) before
native compilation. Publishing the SDK still requires a clean consumer that
resolves published packages without local overrides. Release qualification must
use the packaged bytes; an older local check or another provider's phone trial
does not qualify a new build.

`expo-notices` checks the upstream source revision, registry archives and
license text of both MPL-2.0 runtime peers. The SDK notice gives recipients the
source download URLs, digests and the full patch. The detached consumer checks
the patch in the packed SDK against that source record.
