import { useEffect, useRef, useState } from "react";
import { prns_groups_core as protocol, prns_groups_service as service } from "@prns/app-bindings";
import type { prns_groups as groups } from "@prns/app-bindings";
import { hex } from "../bytes";

/** Changes read per request while looking for unreadable messages. */
export const UNREADABLE_PAGE_SIZE = 50;
/** Requests per refresh. Later refreshes continue from where this one stopped. */
export const UNREADABLE_PAGES_PER_READ = 8;

export type UnreadableMessages = {
  count: number;
  reasons: readonly protocol.GroupUnreadableReason[];
  /** The scan has not reached the newest change yet. */
  partial: boolean;
};
const none: UnreadableMessages = { count: 0, reasons: [], partial: true };
export type Scan = { cursor: groups.GroupChangeToken | undefined; count: number; reasons: Set<protocol.GroupUnreadableReason> };

/** Read one bounded stretch of the retained change feed and count envelopes
 * this identity can never read. They are reported, not dropped. */
export async function scanUnreadable(client: groups.ClientLike, group: ArrayBuffer, scan: Scan, signal: AbortSignal): Promise<{ scan: Scan; caughtUp: boolean }> {
  let current = scan;
  for (let page = 0; page < UNREADABLE_PAGES_PER_READ; page++) {
    const result = await client.changes(group, current.cursor, UNREADABLE_PAGE_SIZE, { signal });
    if (signal.aborted) return { scan: current, caughtUp: false };
    // A gap in the retained feed: count again from what is retained.
    const base = result.historyPruned ? { cursor: undefined, count: 0, reasons: new Set<protocol.GroupUnreadableReason>() } : current;
    const reasons = new Set(base.reasons);
    let count = base.count;
    for (const change of result.changes) {
      if (change.kind.tag === service.GroupChangeKind_Tags.Unreadable) { count++; reasons.add(change.kind.inner.reason); }
    }
    current = { cursor: result.next, count, reasons };
    if (result.next.position >= result.head.position) return { scan: current, caughtUp: true };
  }
  return { scan: current, caughtUp: false };
}

export function useUnreadableMessages(client: groups.ClientLike, group: ArrayBuffer, active: boolean, revision: unknown): UnreadableMessages {
  const groupKey = hex(group);
  const scan = useRef<{ client: groups.ClientLike; group: string; value: Scan } | undefined>(undefined);
  const [result, setResult] = useState<{ client: groups.ClientLike; group: string; value: UnreadableMessages }>();
  useEffect(() => {
    if (!active) return;
    const abort = new AbortController();
    const previous = scan.current?.client === client && scan.current.group === groupKey ? scan.current.value
      : { cursor: undefined, count: 0, reasons: new Set<protocol.GroupUnreadableReason>() };
    void scanUnreadable(client, group.slice(0), previous, abort.signal).then(({ scan: next, caughtUp }) => {
      if (abort.signal.aborted) return;
      scan.current = { client, group: groupKey, value: next };
      const value = { count: next.count, reasons: [...next.reasons].sort(), partial: !caughtUp };
      setResult((old) => old !== undefined && old.client === client && old.group === groupKey && old.value.count === value.count
        && old.value.partial === value.partial && old.value.reasons.join() === value.reasons.join() ? old : { client, group: groupKey, value });
    }).catch(() => { /* The notice is advisory; history itself reports read failures. */ });
    return () => abort.abort();
  }, [client, groupKey, active, revision]);
  return result?.client === client && result.group === groupKey ? result.value : none;
}

export function unreadableReason(reason: protocol.GroupUnreadableReason): string {
  switch (reason) {
    case protocol.GroupUnreadableReason.KeyConsumed: return "The sender may have restored an older copy of their device.";
    case protocol.GroupUnreadableReason.GenerationGap: return "Too many of the sender’s earlier messages were missed.";
    case protocol.GroupUnreadableReason.EpochUnavailable: return "They were sent before the oldest group key this phone keeps.";
    case protocol.GroupUnreadableReason.StateFull: return "This phone’s group state is full until the group owner starts a new key period.";
  }
}
