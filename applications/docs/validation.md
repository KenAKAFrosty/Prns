# Application validation

The [application walkthrough](../README.md) and [product scope](product-scope.md)
describe the code under test. The [validation registry](../../validation/manifest.toml)
owns runnable suites; reusable-library checks stay with their libraries.

## Owning checks

Run from the repository root after the [quickstart](../README.md#quickstart)
setup. Every suite calls a `./tools/prns` task; run the task directly, or the
suite through `python3 validation/run.py run --suite <id>`.

If you installed the app workspace with `--ignore-scripts`, run
`npm --prefix applications run patch:runtime` before any native check.

| Suite | Task | What it checks |
| --- | --- | --- |
| `app-rust-tests` | `repo.app.rust-test` | `cargo test` for the app workspace: installation create/open, policy and owner lifecycle |
| `app-rust-lint` | `repo.app.rust-lint` | `cargo fmt --check` and `cargo clippy -D warnings` for the app workspace |
| `app-bindings` | `repo.app.check` | The committed TypeScript bindings match the generator, including stale files |
| `app-ui` | `repo.app.verify` | TypeScript type-check, Jest tests and the Python tests under `applications/tools` |
| `app-inventory` | `repo.app.inventory` | The production Android and iOS bundles ship only packages in `release/licenses/app-npm/shipped-packages.json` (Linux) |
| `app-licenses` | `repo.app.licenses.check` | The in-app npm, Maven and native notices are current, and the npm production closure has no advisory other than the recorded exceptions for packages that do not ship (Linux) |
| `app-image-swift` | `build.app.image-test` | Builds the real image for macOS and runs the Swift conformance test against its generated bindings (macOS) |
| `app-platform-swift` | `build.app.apple-test` | The platform module's self-contained Swift helpers, such as the private storage root and its backup exclusion (macOS) |

All eight belong to the `prns-chat` group and run only in the path-filtered
[`app` workflow](../../.github/workflows/app.yml): a Linux job and a macOS job.
They are not in `release-critical` and are never selected by other
contributors' pre-push gate. The repository-wide `application-boundary` suite,
run by the main CI's format job, checks that no reusable library depends on
`applications/`.

Regenerate bindings with `./tools/prns run repo.app.generate` after changing
canonical APIs. Never hand-edit generated files or package a second copy of the
native image.

## License evidence

The notices shown in the app are generated from committed evidence, never from
a digest of app or SDK sources, so editing a screen never requires regenerating
committed files.

- npm: `app-inventory` exports both production bundles and maps their source
  maps to `name@version`. A shipped package missing from the allowlist fails; an
  allowlisted package no longer shipped only warns. Notices come from the
  allowlist and the archives pinned in the lockfiles.
- npm advisories: `app-licenses` audits the exact production closure.
  [`advisory-exceptions.json`](../../release/licenses/app-npm/advisory-exceptions.json)
  records the accepted advisories, each in a build or test package that is not
  in a bundle; any other advisory, or an excepted package that starts to ship,
  fails.
- Android Maven and iOS CocoaPods: the evidence under
  [`release/licenses`](../../release/licenses/app-maven/README.md) is collected
  from a Gradle or CocoaPods build and checked against the committed baseline.
  The app-specific license decisions recorded there are proposed by the
  contributor and pending maintainer review.
- Native Rust: generated with `cargo-about` for the app crate's Android and iOS
  graphs. Its dependency graphs are also part of the repository-wide
  `deps-audit.sh`, unsafe-code snapshot and `THIRD_PARTY_NOTICES.md`.

After a dependency change, refresh in this order:

```sh
./tools/prns run repo.app.inventory -- --write
./tools/prns run repo.app.licenses.generate
```

On macOS, set `DYLD_LIBRARY_PATH=/usr/lib` for `cargo-about` if it cannot load
the system libraries. `release/licenses/app-maven` and `release/licenses/app-ios`
can only be refreshed with a Gradle or CocoaPods build; see their README.

## Not in CI

The Android build is not in the app workflow. It needs Gradle and the Android
SDK, which the CI lanes above do not install. To build an unsigned APK and run
the platform's Kotlin unit tests locally:

```sh
python3 applications/tools/licenses/check_android.py
```

`--offline` reuses an existing Gradle cache, and `--inspect-only` checks the
structure of an existing APK without proving that it was built from current
source. Label a result from macOS separately from a Linux one.

## Mobile acceptance

Source checks, host Swift tests, simulator builds, packaged artifacts and
physical trials establish different things. None substitutes for another.
For a distribution candidate, record its source revision, selected image,
toolchain, package hash, signing configuration and device/OS alongside results.
Keep logs, screenshots and per-run notes in CI/release or external trial
artifacts, rather than in these source guides.

Acceptance on the intended mobile build covers:

- Explicit Create/Open, stop during startup, pending-observer Stop, local history
  after network Stop or admission failure, reopen and
  strict failure on damaged or unsupported persisted state.
- Identity selection, signed contact exchange, invitation consent, text/receipt
  exchange and saved-action recovery after interruption.
- Contact discovery between running apps: announce, observe a compatible signed
  card automatically, review/save, and open an already saved contact with its
  private name intact. Check that clearing network announcements and clearing
  recent discoveries are independent of each other and the saved address book.
- Message details for incoming, outgoing and older-membership records: exact
  owner/group/record navigation, device confirmation/removal facts, missing or
  pruned event history and return to the same conversation. Sender time and
  current connection activity must not become invented receipt or attempt times.
- Remove/Leave/Close/Delete and their distinct effects, including retained cleanup
  after visible local deletion. A reset is not evidence of successful recovery.
- Permission changes, Bluetooth/radio transitions, LAN/TCP selection, natural
  suspension and OS restoration where those behaviors are claimed.
- Routed contact-to-invitation journeys, identity switching, other-identity
  activity, light/dark layouts and Back navigation. Inspect actual narrow-screen
  title/menu placement and the full message input and Send control above the
  keyboard, including its suggestion bar; element existence alone is insufficient.
  The “This phone” screen must remain accessible with networking stopped.
- Identity-file review without exposing key bytes to JavaScript; explicit reset,
  rejected cleanup and interrupted-reset recovery on disposable test data.
- Fresh installation and an in-place signed update of supported state, using the
  actual selected development or production identifiers and entitlement profile.

An unsigned APK or host Swift test does not prove phone messaging, radio
behavior, signing or background delivery. Platform capability advertisements and
logical resource budgets do not establish those results either.

## Capacity and distribution limits

The alpha does not require full-capacity stress runs. Representative workload
measurements and the optional large qualification commands in the
[group guide](../../prns-groups/README.md) have separate scope from ordinary
correctness checks. Host timings and memory measurements are not mobile capacity
guarantees, and qualification targets are not domain count caps.

The [release policy](../../docs/release.md) and the dependency and attribution
checks apply independently. Passing source or package checks does not waive
unresolved dependency-policy findings or qualify public distribution. The
[SDK qualification guide](../../prns-expo/docs/qualification.md) describes the
SDK's own source-preview and consumer limits.
