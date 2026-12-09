# Remote Control setup

This document covers three additions to Remote Control setup: public cards for
exchanging controller and target public keys, saving a target-access record on a
controller, and granting a controller over USB on ESP boards. Invitation pairing
is unchanged. None of this code depends on an application's onboarding,
messaging or group membership.

## Connection, authorization and configuration are separate

A controller needs both a grant on the target and trusted target identity/access
information saved locally. Connecting to a transport establishes neither. A
successful firmware update also establishes neither.

Applications can finish initial setup without a board. When someone chooses to
add a board, they can keep its radio configuration, change it deliberately, or
finish configuration later. Failed configuration must not remove saved access.
Use an authenticated request to verify access separately from importing a card.

Ordinary firmware updates preserve the target identity, controller grants and
radio settings. Creating a new identity or replacing ownership is a separate,
explicit provisioning operation. Do not silently re-enroll a controller during
status recovery or reconnect.

## Public cards

The allocation-free codec lives in
[`public_card`](../prns-core/src/remote_control/public_card/mod.rs). A controller
card contains a controller public key. A target-access card contains the recipient
controller public key, target public key, explicit authority and request set.
The bounded version-1 binary format uses the `prns-rc:` hexadecimal text carrier.
Literal vectors, malformed-key cases and exact permission round trips are tested.

Cards contain no private keys, signatures or claim of current authorization.
The caller must trust their source. A target-access import verifies the complete
recipient key against the live local controller, rejects a different existing
access record, and returns success only after persistence and activation. An
explicit replacement API remains available for reviewed replacements. Once
accepted, an import continues even if its caller stops waiting.

The headless controller supports card exchange and delegation between independent
controllers through the shared codec and runtime APIs. Raw public-key entry
remains supported. Existing clients need a small adapter to consume cards; card
exchange requires a client that implements this format.

### Why these are not contact cards

[Contact cards](../prns-contact-card/README.md) and Remote Control public cards
answer different questions. A contact card is a statement one identity signs about
itself: this key, for this service, under a name its owner chose. A target-access
card describes a relationship between two keys: which controller may use which
target, with what authority and requests. A signature would not make that
relationship true. The target's own grant table is the authority, and the
controller checks it with an authenticated request after import. The codec also
has to run in `no_std` firmware without the contact-card crate.

Neither format has a checksum. A damaged `prns-rc:` card usually fails to decode;
a damaged recipient key is rejected because it does not match the local
controller, and a damaged target key is caught when the authenticated check fails.

## USB enrollment on ESP boards

Capability-gated USB-Auto messages submit a public controller key against the
board's existing target identity. S3, S3FN8 and C6 compositions use the same
bounded enrollment owner and durable grant API. The adapter accepts local USB
requests; it does not forward enrollment through the Reticulum network.

See the [wire specification](../prns-core/src/interfaces/usb_auto/serial-enrollment.md)
and shared Rust/JavaScript vectors. The browser selects the ESP adapter through
its existing board catalog, checks capability and target identity, and exports a
target-access card only after a matching durable `Saved` receipt.

Pending receipts mean startup/save is still in progress. After two minutes,
checking pauses while retaining the owned USB connection and transaction.
**Continue checking** resumes status reads. **Stop checking** releases the
connection; it does not cancel or resubmit authorization. Missing, stale or
mismatched receipts remain unknown. An open page can reconcile its retained
attempt without replaying the grant.

### Trust model

USB presence is the credential. A host connected to the board's USB data lines
can grant any controller key Administrator authority with every locally supported
request. The board asks for no button press, display prompt or time window. This
matches nRF boards, whose USB control requests already grant the same way.

- **What protects it.** Enrollment is served only on the local USB port, after a
  USB-Auto Hello handshake, and never from the Reticulum network. The request must
  name the board's complete target public key, so a page cannot enroll into a
  different board than the one it inspected. The key is not a secret: a status
  query returns it.
- **Why there is no confirmation.** Several of these images have no display or
  button, and the browser flow assumes that the person holding the cable owns the
  board. Boards that do have a display offer the Pairing menu, which requires
  approval on the board.
- **What a hostile host can do.** A computer, phone or charging station with data
  lines can make its own key an administrator. A power-only charger cannot. A
  duplicate of a completed transaction does not grant again.
- **How to revoke.** An administrator controller sends `RevokeController` for the
  unwanted key. Firmware updates keep grants; a full flash erase removes every
  grant together with the target identity.

Do not leave a board you control connected to a USB host you do not trust.

## Runtime serial logging

Normal ESP runtime serial logs are disabled because log writes can interrupt
USB-Auto frames. Explicit diagnostic logging builds are not qualified for
simultaneous serial enrollment. Boot diagnostics remain available.

## Pairing menu on display boards

E290, V3/V3.1, V4/S3R2, V4 R8/S3R8 and T-Beam S3 Supreme expose the shared
**Pairing** menu. They reuse invitation, confirmation and durable-completion
state. V3 uses the S3FN8 SRAM runtime and shared pairing UI without PSRAM.

## Scope and qualification

The [maintainer checklist](remote-control-maintainer-testing.md) separates
software, build and physical evidence. Headless ESP targets retain serial setup.
Each board must pass its own firmware resource checks before physical acceptance;
a successful host test does not establish embedded memory headroom. This setup
path does not implement nRF menu integration, Tracker V2 support, group delivery
or private-key sharing. App consumers use the same public setup APIs.
