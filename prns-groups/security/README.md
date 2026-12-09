# Group security

This directory holds the security layer of `prns-groups`. It has one
implementation: [`prns-groups-mls`](mls-rs/README.md), an adapter over unmodified
`mls-rs` 0.57 with ciphersuite 0x0001.

The adapter is a separate Cargo workspace with its own lockfile. It builds as
`no_std` with `alloc`, for host targets and for `thumbv7em-none-eabihf` and
`riscv32imac-unknown-none-elf`.

The threat model, owner failure modes and key-lifetime limits are in
[security](../docs/security.md). The design reasons for MLS are in
[design](../docs/design.md#why-mls--why-mls-rs).
