import { prns_groups_core as protocol } from "@prns/app-bindings";

/** The phone's wall clock, unsynchronised, as prns-groups' own `SystemClock`
 * reports it: a zero-width interval at the current second, or `Unknown` when
 * the clock reads before 1970. Native retry and expiry checks stay
 * authoritative and can refuse a wrong clock. */
export function deviceClock(now = Date.now()): protocol.GroupClockReading {
  if (!Number.isFinite(now) || now < 0) return new protocol.GroupClockReading.Unknown();
  const seconds = BigInt(Math.floor(now / 1000));
  return new protocol.GroupClockReading.Trusted({ lower: seconds, upper: seconds });
}
