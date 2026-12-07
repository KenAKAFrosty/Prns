import { prns_service_runtime_uniffi as runtime } from "@prns/app-bindings";

export type ServiceStatus = runtime.ServiceRuntimeStatus;

/** How often the provider re-reads the runtime status while the app is in
 * front. The service runtime offers no status notification to wait on. */
export const STATUS_REFRESH_MS = 2_000;
/** How often the identity catalog is re-read while the app is in front. */
export const CATALOG_REFRESH_MS = 5_000;

export function localReady(status: ServiceStatus | undefined): boolean {
  return status?.local.tag === runtime.ServiceLocalStatus_Tags.Ready;
}
/** The runtime holds nothing: it closed, or local data never opened. */
export function released(status: ServiceStatus | undefined): boolean {
  const tag = status?.local.tag;
  return tag === runtime.ServiceLocalStatus_Tags.Closed || tag === runtime.ServiceLocalStatus_Tags.Failed;
}
/** The running host's generation, once it is ready. */
export function networkGeneration(status: ServiceStatus | undefined): bigint | undefined {
  return status?.network.tag === runtime.ServiceNetworkStatus_Tags.Ready ? status.network.inner.generation : undefined;
}
export function networkReady(status: ServiceStatus | undefined): boolean {
  return networkGeneration(status) !== undefined;
}
/** Networking can be stopped: a host is starting, running or still holding something. */
export function networkActive(status: ServiceStatus | undefined): boolean {
  const Network = runtime.ServiceNetworkStatus_Tags;
  const tag = status?.network.tag;
  return tag === Network.Starting || tag === Network.Ready || tag === Network.Stopping || tag === Network.Unresolved;
}

export function localLabel(status: ServiceStatus | undefined): string {
  if (status === undefined) return "Not opened";
  switch (status.local.tag) {
    case runtime.ServiceLocalStatus_Tags.Opening: return "Opening";
    case runtime.ServiceLocalStatus_Tags.Ready: return "Open";
    case runtime.ServiceLocalStatus_Tags.Closing: return "Closing";
    case runtime.ServiceLocalStatus_Tags.Closed: return "Closed";
    case runtime.ServiceLocalStatus_Tags.Failed: return "Could not open";
    case runtime.ServiceLocalStatus_Tags.Unresolved: return "Not fully closed";
  }
}
export function networkLabel(status: ServiceStatus | undefined): string {
  if (status === undefined) return "Not started";
  switch (status.network.tag) {
    case runtime.ServiceNetworkStatus_Tags.Offline: return "Offline";
    case runtime.ServiceNetworkStatus_Tags.Starting: return "Starting";
    case runtime.ServiceNetworkStatus_Tags.Ready: return "Running";
    case runtime.ServiceNetworkStatus_Tags.Stopping: return "Stopping";
    case runtime.ServiceNetworkStatus_Tags.Failed: return "Failed";
    case runtime.ServiceNetworkStatus_Tags.Unresolved: return "Not fully stopped";
  }
}

/** A short description of a generated error or tagged failure, for display. */
export function describeFailure(value: unknown): string {
  if (value instanceof Error) return value.message || value.name;
  if (typeof value === "object" && value !== null && "tag" in value) {
    const { tag } = value as { tag: unknown };
    const inner = (value as { inner?: unknown }).inner;
    const detail = typeof inner !== "object" || inner === null ? undefined : Object.values(inner)
      .filter((field) => typeof field === "string" || field instanceof Error).map(describeFailure)[0];
    return detail === undefined || detail === "" ? String(tag) : `${String(tag)}: ${detail}`;
  }
  return String(value);
}
const abandoned = (retry: runtime.ServiceCleanupRetry) => retry === runtime.ServiceCleanupRetry.Abandoned ? " Restart the app to release it." : "";
export function localFailure(status: ServiceStatus | undefined): string | undefined {
  const local = status?.local;
  if (local?.tag === runtime.ServiceLocalStatus_Tags.Failed) return `Saved data could not be opened (${describeFailure(local.inner.cause)}).`;
  if (local?.tag === runtime.ServiceLocalStatus_Tags.Unresolved) {
    return `Saved data did not finish closing (${describeFailure(local.inner.cause)}).${abandoned(local.inner.retry)}`;
  }
  return undefined;
}
export function networkFailure(status: ServiceStatus | undefined): string | undefined {
  const network = status?.network;
  if (network?.tag === runtime.ServiceNetworkStatus_Tags.Failed) return `Networking failed (${describeFailure(network.inner.cause)}).`;
  if (network?.tag === runtime.ServiceNetworkStatus_Tags.Unresolved) {
    return `Networking did not finish stopping (${describeFailure(network.inner.cause)}).${abandoned(network.inner.retry)}`;
  }
  return undefined;
}

/** A structural key for generated values, so an unchanged status or catalog
 * read does not re-render the app. */
export function structuralKey(value: unknown): string {
  return value === undefined ? "" : JSON.stringify(value, (_key, field: unknown) => {
    if (typeof field === "bigint") return `${field.toString()}n`;
    if (field instanceof Error) return { ...field, name: field.name, message: field.message };
    if (field instanceof ArrayBuffer) return Array.from(new Uint8Array(field));
    return field;
  });
}
