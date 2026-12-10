import { useCallback, useRef, useState } from "react";
import { useFocusEffect } from "expo-router";
import { useForeground } from "./use-foreground";

export function useRouteActive(): boolean {
  return useRouteLease().active;
}

/** Async completions can update their captured data but navigate only while
 * their original route still owns focus. Native accepted work is unaffected. */
export function useRouteLease() {
  const foreground = useForeground();
  const foregroundNow = useRef(foreground);
  foregroundNow.current = foreground;
  const focusedNow = useRef(false);
  const [focused, setFocused] = useState(false);
  useFocusEffect(useCallback(() => {
    focusedNow.current = true; setFocused(true);
    return () => { focusedNow.current = false; setFocused(false); };
  }, []));
  const isCurrent = useCallback(() => focusedNow.current && foregroundNow.current, []);
  return { active: focused && foreground, isCurrent };
}

/** Router parameters must remain scalar; repeated parameters are rejected. */
export function scalar(value: string | string[] | undefined): string | undefined {
  return typeof value === "string" ? value : undefined;
}

/** The matched route pattern without layout groups, such as
 * `conversations/group/[group]/invite`. */
export function routePattern(segments: readonly string[]): string {
  return segments.filter((segment) => !(segment.startsWith("(") && segment.endsWith(")"))).join("/");
}
export type ParentRoute = { path: string; label: string; group?: string };
const conversationChildren = new Set([
  "conversations/group/[group]/invite", "conversations/group/[group]/details", "conversations/group/[group]/delivery",
  "conversations/group/[group]/message/[incarnation]/[message]",
]);
/** Where the shell's back button leads from a matched route. */
export function parentRoute(pattern: string, group: string | undefined): ParentRoute | undefined {
  if (conversationChildren.has(pattern) && group !== undefined && /^[0-9a-f]{64}$/.test(group)) {
    return { path: "/conversations/group/[group]", label: "Conversation", group };
  }
  if (pattern.startsWith("conversations/") && pattern !== "conversations") return { path: "/conversations", label: "Conversations" };
  if (pattern === "nodes/phone") return { path: "/nodes", label: "Nodes" };
  if (pattern.startsWith("contacts/")) return { path: "/contacts", label: "Contacts" };
  if (pattern.startsWith("more/identities/")) return { path: "/more/identities", label: "Identities" };
  if (pattern.startsWith("more/settings/")) return { path: "/more/settings", label: "Settings" };
  if (pattern.startsWith("more/")) return { path: "/more", label: "More" };
  return undefined;
}
