# App native bindings

This package holds the TypeScript APIs generated from the one `prns_chat_app`
image. The image selects the host, identity, group, text, contact-card and
archive services through `prns-service-runtime-uniffi`. The app adds no domain
methods or copied records of its own.

Import `@prns/app-bindings` in React Native to install the generated namespaces,
check their UniFFI ABI checksums and check the app API version. The package
exports the owning namespace names. Subpaths such as
`@prns/app-bindings/prns_groups` expose a whole generated domain module;
initialize the native entry once before using them. Plain `index.ts` exports
values and types without installing native bindings.

The host converters are re-exported from `personal-rns-expo/bindings`.
That SDK is staged at `applications/target/expo-sdk` from the same image recipe,
and it alone packages the native library. Swift and Kotlin are generated into
the staged SDK during the build and are not committed; only the TypeScript that
`tsc` and Metro need is.

| Task | What it does |
| --- | --- |
| `./tools/prns run repo.app.generate` | Regenerate the TypeScript and stage the SDK |
| `./tools/prns run repo.app.check` | Check that the committed files match the generator, including stale files |

Never edit the generated files by hand. The app maintains only its image
selection and its API version.
