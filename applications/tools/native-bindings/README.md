# App image and bindings

PRNS Chat ships one native library, `prns_chat_app`. It contains the host, the
service runtime and the app's own Rust functions. These scripts select that
image, generate the app's TypeScript bindings from it and stage a copy of the
[Expo SDK](../../../prns-expo/README.md#native-compositions) that loads it.

| File | What it does |
| --- | --- |
| `image.json` | Names the crate and library. The bindings and the staged SDK both read it, so they always describe the same image |
| `outputs.json` | Lists the generated files under `prns/bindings`, so the check also finds stale ones |
| `generate.py` | Writes the TypeScript bindings, stages and compiles the SDK at `applications/target/expo-sdk`, and builds the image for iOS or Android |
| `check_image.py` | Builds the image for macOS, compiles its generated Swift and runs `image_conformance.swift` against it |

## Generating

Run from the repository root after installing the SDK's and the core's
dependencies (see the [quickstart](../../README.md#quickstart)):

```sh
./tools/prns run repo.app.generate        # bindings, then the staged and compiled SDK
./tools/prns run repo.app.check           # committed bindings match the image; stages nothing
./tools/prns run build.app.ios -- --sim-only --targets aarch64-apple-ios-sim
./tools/prns run build.app.android -- --targets arm64-v8a
./tools/prns run build.app.image-test     # macOS only
```

The first run fetches and builds the pinned binding generator from
[`tools/uniffi/react-native.json`](../../../tools/uniffi/react-native.json) into
`target/ubrn-tooling`. Pass `--cache-dir` or set `PRNS_UBRN_CACHE` to share one
cache between checkouts.

## What generation writes

- `prns/bindings/typescript/`: one generated module per Rust namespace in the
  image. The generator's own `index.ts` is dropped because it would initialize
  the SDK's host namespace a second time.
- `prns/bindings/typescript/prns_host_uniffi.ts`: a one-line re-export of
  `personal-rns-expo/bindings`. Other namespaces import the host's types through
  it, and the SDK checks the image and the runtime patch before anything uses
  them.
- `prns/bindings/index.ts` and `index.native.ts`: export every namespace. The
  native entry also initializes each one (which checks UniFFI's ABI checksums)
  and compares `appApiVersion()` with `APP_API_VERSION` in
  [`lib.rs`](../../prns/chat-app/src/lib.rs).

A new Rust namespace or method needs no change here. Swift and Kotlin bindings
are generated into the staged SDK when the image is built and are not committed.

## Android qualification

[`check_android.py`](../licenses/check_android.py) builds the arm64 image,
prebuilds the Android project, runs the Kotlin unit tests and inspects the
unsigned APK. It needs Gradle, an Android SDK and the NDK, and writes its logs
and `report.json` to `applications/target/android-qualification/`.
