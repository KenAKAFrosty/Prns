# prns-groups-uniffi

Swift and Kotlin bindings for the local group client. A separate workspace.
This crate adds only the owner object; the domain types and `Client` methods
are generated from their Rust declarations. The API is in
[usage](../../docs/usage.md).

- `GroupLocalOwner.createNew` and `openExisting` take a path, a `KeyLease` from
  `prns-identities-uniffi`, a queue capacity and a cache size. They block; call
  them off the UI thread.
- `client()` returns the generated `Client`.
- `shutdown()` stops new work and returns `GroupClose`; `wait()` reports
  cleanup. Await it before reopening the file. Kotlin's generated `close()`
  only frees the wrapper, so the name `shutdown()` is deliberate.
- The `image` member builds one native library, `prns_group_services`. Generate
  every namespace from it into one Swift module. Objects from separately loaded
  libraries must not be mixed.
- The `text` and `network` features are off. The bindings need no Reticulum
  host. Generated code is not committed.

Checks, from the repository root:

```sh
python3 prns-groups/bindings/uniffi/tests/check_profile.py
python3 prns-groups/bindings/uniffi/tests/check_swift.py   # macOS, Xcode tools
python3 prns-groups/bindings/uniffi/tests/check_kotlin.py  # Java 17+, Gradle 9.3.1
```

`PRNS_KOTLIN_GRADLE` selects a Gradle executable; `PRNS_KOTLIN_OFFLINE=1` uses
only cached dependencies.
