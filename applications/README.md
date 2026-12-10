# PRNS Chat

PRNS Chat is an alpha phone app (Expo / React Native, iOS and Android). It lets
you create named identities, exchange signed contact cards by QR code or link,
chat in groups, and manage Reticulum nodes you are authorized for.

It is the first user of the group-chat foundation
([`prns-groups`](../prns-groups/README.md) through
[`prns-service-runtime`](../prns-service-runtime/README.md)) and is for internal
testing only. It works over LAN and TCP without a radio board.

## What works and what does not

Works today:

- Several named identities on one phone, each with its own contacts and
  conversations.
- Signed contact cards: show yours as a QR code or link, scan or paste someone
  else's, review it, then save it. Find people lists nearby compatible
  announcements; it never saves anyone automatically.
- Group conversations with invitations, text messages, per-device delivery
  confirmations, member removal, Leave, Close and local Delete.
- Saved LAN and TCP connections, and optional Bluetooth.
- Nodes: a read-only view of this phone, plus pairing with and managing remote
  nodes that grant this phone access.
- Read-only network inspection: connections, traffic, routes and announcements.

Alpha limits. Read these before you install it:

- Keys and messages are stored unencrypted in the app's private folder. The
  folder is excluded from device backups and device-to-device transfer (iOS
  `isExcludedFromBackup`; Android `allowBackup=false` plus data extraction
  rules), so there is also no way to move it to a new phone. Use
  test identities. Wrapping the keys with the iOS Keychain or Android Keystore
  is planned follow-up work.
- There is no backup or restore, no attachments, no notifications and no
  multi-device sync. Keep the app open for reliable delivery.
- A new installation connects to the **PRNS Chat test relay**, a TCP node at
  `prns.fly.dev:4242`, by default. The contributor runs it on Fly.io; its
  deployment is proposed in a separate pull request (#325). It gives alpha
  testers a reachable peer. Every phone running the app connects to it, and the
  relay sees the announcements and traffic the phone sends through it. You can
  disable or remove it under Connections. The alternative considered was to
  ship it disabled and let setup offer it.
- On Android, contact-card scanning uses Google ML Kit, which is proprietary and
  sends usage metrics to Google. The scanner says so before it opens the camera.
  Pasting a contact link works without it.
- Nothing written by an earlier alpha build is migrated. The app recognises
  saved data from an earlier build, says so on the setup screen and offers the
  local reset; group storage formats start at version 1 in this release.
- The LoRa screen configures Sub-GHz profiles only. 2.4 GHz support for Base
  Duo is on upstream `trunk` (`f2e32875a`) but not on `main`; the screen can add
  it once that reaches `main`.
- No physical-phone, radio or signed-package qualification has been run. See
  [validation](docs/validation.md).

[Product scope](docs/product-scope.md) lists every feature and limit, including
the open question on bundle identifiers and the `rns-contact://` scheme.

## Quickstart

Run everything from the repository root. You need Node 24.18.0, npm 11.16.0,
Python 3.11+ and Rust 1.96.0 (rustup picks it up from `rust-toolchain.toml`). The
app needs a custom native build; Expo Go cannot load its Rust image. On Linux,
also install `libdbus-1-dev` and `pkg-config`.

Build the JavaScript core and install the SDK's compiler. Then generate the
app's bindings and stage and compile its copy of the
[Expo SDK](../prns-expo/README.md#native-compositions) at
`applications/target/expo-sdk`. Finally, install the app workspace:

```sh
npm install --global npm@11.16.0
npm --prefix prns-js ci --ignore-scripts && npm --prefix prns-js run build:code
npm --prefix prns-expo ci --ignore-scripts
./tools/prns run repo.app.generate
npm --prefix applications ci
```

Installation applies the SDK's [runtime patch](../prns-expo/README.md#runtime-patch)
to `@ubjs/react-native` `0.31.0-6`. If you install with `--ignore-scripts`, run
`npm --prefix applications run patch:runtime` before building native code.

Android needs Java 17, Android SDK platform 37, NDK 27.2.12479018 and
`cargo-ndk` 4.1.2. Build an arm64 image, then launch on a device or arm64
emulator (use `--targets x86_64` for an x86_64 emulator):

```sh
rustup target add aarch64-linux-android
./tools/prns run build.app.android -- --targets arm64-v8a
(cd applications/prns/app && npx expo run:android --device)
```

iOS needs macOS with Xcode 27.1 and CocoaPods 1.16.2. Build for an Apple Silicon
simulator, then launch:

```sh
rustup target add aarch64-apple-ios-sim
./tools/prns run build.app.ios -- --sim-only --targets aarch64-apple-ios-sim
(cd applications/prns/app && npx expo run:ios)
```

For a physical iPhone, add `aarch64-apple-ios` to `--targets` and run
`npx expo run:ios --device` with your own signing. The default variant is
**PRNS Chat Dev**; `PRNS_APP_VARIANT=production` selects the production
identifiers and the iOS multicast entitlement, which the signing profile must
include.

Once the native app is installed, `npm --prefix applications/prns/app start`
serves JavaScript changes. Rebuild the image and the native app after changing
Rust exports or platform code.

Check your change before you push:

| Task | What it checks |
| --- | --- |
| `./tools/prns run repo.app.verify` | TypeScript type-check, Jest tests and the app's Python tooling tests |
| `./tools/prns run repo.app.check` | Committed TypeScript bindings match the generator |
| `./tools/prns run repo.app.rust-test` | The app's Rust crate tests |
| `./tools/prns run repo.app.rust-lint` | Rust formatting and clippy with warnings denied |

[Validation](docs/validation.md) lists every suite and what CI runs.

## Source map

| Area | Entry points | What it does |
| --- | --- | --- |
| Rust product crate | [`prns/chat-app`](prns/chat-app/src/lib.rs), [`policy.rs`](prns/chat-app/src/policy.rs) | Creates and opens the installation, keeps its keys, sets resource budgets and default connections, and selects the one native image |
| Platform module | [`prns/platform`](prns/platform/README.md) | Expo config plugin, Create/Open/Stop, permissions, process restoration and reset |
| Generated APIs | [`prns/bindings`](prns/bindings/README.md) | TypeScript namespaces generated from the image, plus the app API-version check |
| Image tooling | [`tools/native-bindings`](tools/native-bindings/README.md) | Builds the image, generates bindings and stages the SDK |
| License tooling | [`tools/licenses`](tools/licenses) | Bundle inventory and the in-app npm, Maven and native notices |
| Startup and navigation | [`app/`](prns/app/app/_layout.tsx), [`runtime/`](prns/app/src/runtime/InstallationProvider.tsx), [`Shell.tsx`](prns/app/src/ui/Shell.tsx) | Routes, layout, installation status and identity activity |
| Identities and contacts | [`Identities.tsx`](prns/app/src/Identities.tsx), [`IdentityPanel.tsx`](prns/app/src/IdentityPanel.tsx), [`ContactList.tsx`](prns/app/src/ContactList.tsx) | Identity selection, contact exchange, discovery and the address book |
| Conversations | [`messaging/`](prns/app/src/messaging/Messaging.tsx) | Conversation list, history, drafts, invitations, message details and saved actions |
| Network | [`connections/`](prns/app/src/connections/Connections.tsx), [`nodes/`](prns/app/src/nodes/Nodes.tsx), [`NetworkInspection.tsx`](prns/app/src/NetworkInspection.tsx) | Saved connections, node management and read-only inspection |

## Architecture

The Rust crate selects one native image, `prns_chat_app`. It is built on
`prns-service-runtime`, which hosts the identity, group, contact-card and archive
services. The app adds no group or identity engine of its own; it calls the APIs
generated from that image. The general [Expo SDK](../prns-expo/README.md)
supplies the platform mechanics and packaging and does not import this app.

The installation keeps a controller key and a management-target key separate
from the messaging identities. Its Remote Control configuration starts with no
controllers and does not announce itself.

A request goes through these steps:

1. The platform opens the local data first and waits until it is ready. Only then
   does it ask for optional permissions and start networking. If networking is
   refused, saved contacts and history stay readable.
2. The UI gets the installation owner from `appOwner()` and watches its status.
3. Each identity screen gets that identity's contact and group clients. The
   conversation list reads bounded pages; a focused screen reads only the
   conversation, invitation or message it shows.
4. Before sending, the app saves the action to local storage. If the app is
   closed or the reply is lost, it finds the saved action on next launch and asks
   the native layer whether it was already applied, so nothing is sent twice. A
   saved action this build cannot read is kept, never replayed, and the person
   can discard it with **Discard unsent action**.
5. Stop ends network work and waits for native cleanup. Local data stays open.
   Closing a React screen does not shut anything down; the installation owner
   does that.

The UI stores only presentation state: navigation and form choices
(`view-state.ts`), one draft per conversation (`messaging/drafts.ts`) and the one
saved action (`messaging/input.ts`). Contacts, conversations, history and
retained work live in the native stores.

The saved action is app-owned JSON in AsyncStorage, one per identity, under the
key `prns.app.v1.group-input.<identity>`:

```json
{ "version": 3, "identity": "<identity hex>", "id": "<request id hex>",
  "intent": { "kind": "publish", "group": "<hex>", "namespace": 1, "schema": 1,
              "targets": { "kind": "otherMembers" }, "body": "<hex>" } }
```

Byte strings are lowercase hex and 64-bit numbers are decimal strings, so the
form does not depend on the generated bindings' encoding. `intent.kind` is one
of `publish`, `create`, `invite`, `respond`, `cancelInvitation`,
`dismissInvitation`, `removeMember`, `leave`, `close` or `deleteLocal`, each with
exactly the fields listed in `IntentJson`; any other key, version or value makes
the whole action unreadable.

Change domain behavior in its own library and regenerate with
`./tools/prns run repo.app.generate`. Change product policy in
`prns/chat-app/src/policy.rs`, and platform choices in `prns/platform` and
`prns/app/app.config.ts`. Expo's generated `ios/` and `android/` folders and the
staged SDK are build outputs; do not commit them.
