# Bluetooth session recovery

How native Bluetooth sessions keep, close and replace connections. The optional
liveness probes have their own
[wire specification](../prns-core/src/interfaces/bluetooth_auto/liveness/native-liveness.md).
Physical restart, silent-peer expiry, long idle and OS lifecycle behaviour need
separate acceptance on the actual app and firmware builds.

## Behaviour

- **The healthy incumbent stays.** A competing Hello alone never evicts a working
  connection. A greeting's identity is unauthenticated, so it cannot prove an
  address association either. Challengers are rejected by the existing bounded
  connection policy; no queue of pending challengers is kept.
- **Close notifications name an exact session.** Tokio compares the admission's
  `TokioInterfaceStatus` with `same_instance`, so a delayed notification cannot
  remove a newer member at the same identity and address.
- **The control owner lives as long as the session.** `BleLink::into_parts`
  returns a source, a sink and an optional `BleControl`. Native connections keep
  the control for the whole session; Columba has none. A control Close or receive
  error ends only that member.
- **On Embassy, dropping any owner of a session closes it; the slot is reusable
  only after all owners are dropped.**
- **Android leases one physical connection.** The lease covers the handshake,
  both data halves and the control owner. Its final drop retires only that
  connection, and connection-ID reuse is checked.
- **Apple tracks each session's phase** (handshaking, settled or retired).
  Dropping the control owner retires it; a failed handshake can be replaced only
  after both receivers end. At startup Apple replaces a restored legacy service
  with a fresh one, and malformed or duplicate restored services fail startup.
- **A control write completes at a backend-specific point**, never at queue
  admission:

  | Backend | Completion point |
  | --- | --- |
  | Android client | Matching characteristic-write callback |
  | Android server | Matching notification callback, fenced by registration and retained owner |
  | nRF central | Acknowledged GATT write response |
  | nRF peripheral | Connection-local notification completion count from `on_notify_tx_complete` |
  | Trouble central | Acknowledged GATT write response |
  | Trouble peripheral | Subscribed notification admitted to the host's outbound queue |

  None of these proves peer liveness. A resumed send joins its original operation
  and deadline; a late callback cannot turn expiry into success. Expiry retires
  the physical attempt. On nRF and Trouble, cancelling an admitted write retires
  the connection before its response lane is released.
- **Liveness runs only on Tokio with Apple and Android backends.** Embedded, BlueZ
  and WinRT do not opt in and keep legacy behaviour.
- **Startup limits** stay at 8 s on Android and 15 s on Apple. Late callbacks
  cannot extend them.
- **Shutdown sends nothing.** It tears down local sessions and radio resources;
  settled peers get no graceful-close message.

## Acceptance

Automated suites cover supported and legacy peers, unsupported and stalled
capability reads, incumbent protection, probe deadlines, cancellation and
callback ownership. They do not qualify physical behaviour.

Physical acceptance repeats the baseline, restart and send journey in both
directions on rebuilt iOS and Android binaries, without a manual announce,
Bluetooth reset or another transport. Record delivery, duplicate count, unchanged
persisted records and the actual reconnect time, in both native roles. Android
app-interface off/on, iOS system-radio recovery, permission loss, silent-peer
expiry, long idle and natural suspension remain separate gaps. First confirm that
both nodes stay Running through an interval save; a stopped persistence worker is
not a Bluetooth recovery failure.
