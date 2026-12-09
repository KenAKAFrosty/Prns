# Composable capabilities

Prns separates networking, storage, identity ownership and contact exchange into
libraries. Applications choose the ones they need and own their configuration,
composition and lifetime. A row is added here when its owning crate lands.

## Choose an owner

| Need | Owner and guide | Consumer responsibility |
| --- | --- | --- |
| Reticulum routing, Links and interfaces | [Rust facade](../personal-rns/README.md), [host runtime](../prns-host/impls/runtime/README.md) | Interface selection, host lifetime and service admission |
| Private files and bounded blocking work | [Storage](../prns-storage/README.md) | Domain schemas, transactions and recovery |
| Keys and named-identity lifecycle | [Identities](../prns-identities/README.md) | Storage paths, limits, service configuration and activation |
| Signed identity and service claims | [Contact cards](../prns-contact-card/README.md) | Trust, consent and address-book policy |
| Saved TCP relays and LAN discovery for a host | [Saved connections](../prns-host/impls/runtime/src/connections/README.md) | Initial profiles, the store path and when to bind a running host |
| Encrypted records, enrollment and device receipts | [Groups](../prns-groups/README.md) | Group profiles, local budgets and optional network scheduling |
| Text within group records | [Text profile](../prns-groups/profiles/text/README.md) | Conversation presentation and history policy |

If a call's result is unknown, retry with the same request ID; a new ID would run
the action twice.
