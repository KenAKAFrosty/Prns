import { prns_groups as groups } from "@prns/app-bindings";

/** Whether this identity authored the message, record or invitation. */
export function isOutgoing(item: { direction: groups.GroupDirection }): boolean {
  return item.direction === groups.GroupDirection.Outgoing;
}
