# Native Bluetooth liveness

This optional extension lets two native Prns peers detect a settled BLE session
whose peer stopped responding. It adds one read-only characteristic and two
native control messages. Peers that do not read the characteristic never see the
new messages. Columba sessions have no native control channel and stay outside it.

## Capability characteristic

| Field | Value |
| --- | --- |
| UUID | `37145b00-442d-4a94-917f-8f42c5da28e9` (`NATIVE_LIVENESS_UUID`, native service suffix `e9`) |
| Access | Read only |
| Value | Exactly six bytes `50 52 4e 53 01 01`: ASCII `PRNS`, format version `1`, feature set `1` |

Any other value, a missing characteristic or a completed read error means the
peer does not support liveness; the session continues without it. The central
reads the characteristic before subscribing to notifications, within the native
startup deadline. A read that never completes ends that physical connection
attempt.

## Roles

- **Initiator.** A central that read the supported value on this exact connection.
  It sends its first probe as soon as the session settles.
- **Listener.** The peripheral. It answers probes, and starts its own probes and
  deadlines only after receiving a valid probe on this session. A listener whose
  peer never sends one keeps legacy behaviour.

A peer only publishes the characteristic after its runtime opts in, so a backend
that cannot drive the protocol never advertises support.

## Control messages

Both messages travel on the existing native control characteristic, within its
153-byte control limit. The nonce is an eight-byte big-endian unsigned integer.

| Tag | Message | Body |
| --- | --- | --- |
| `04` | Probe | nonce |
| `05` | Probe reply | nonce of the probe being answered |

Nonces start from fresh per-session entropy and increase by one per probe. They
never wrap: a session that exhausts them, or sees its clock go backwards, is
retired. Nonces correlate replies; they do not authenticate the peer.

## Timers

| Timer | Value | Rule |
| --- | --- | --- |
| Probe interval | 30 s (`LIVENESS_IDLE_MS`) | The next probe is due 30 s after a matched reply. A listener's first probe is due 30 s after it activates. |
| Probe budget | 30 s (`LIVENESS_OPERATION_MS`) | From the probe's due time, both the local write and the matching reply must complete. Queue waits and retries do not renew it. |
| Reply budget | 30 s, capped | One write budget per reply, never later than an earlier outstanding expiry. |
| Reply rate | 1 s (`LIVENESS_REPLY_INTERVAL_MS`) | At most one reply is admitted per second; extra probes are ignored and the retained nonce is not replaced. |

Wrong, late or duplicate replies, greetings, data traffic and competing
connections never postpone a deadline. When a budget expires the session is
retired locally. That means the peer did not respond in time, not that its
application died; a long local suspension can expire a session on resume.

The policy is [`LivenessPolicy`](mod.rs): at most one outstanding probe, one
pending reply and one active write, with no timers, allocation or I/O of its own.
