// Service runtime enums and status values for tests that mock the bindings.
// The generated enums are strings, so these match them exactly.
export const serviceRuntimeMock = {
  ServiceLocalStatus_Tags: { Opening: "Opening", Ready: "Ready", Closing: "Closing", Closed: "Closed", Failed: "Failed", Unresolved: "Unresolved" },
  ServiceNetworkStatus_Tags: { Offline: "Offline", Starting: "Starting", Ready: "Ready", Stopping: "Stopping", Failed: "Failed", Unresolved: "Unresolved" },
  ServiceCleanupRetry: { Available: 0, Abandoned: 1, 0: "Available", 1: "Abandoned" },
};
type Local = keyof typeof serviceRuntimeMock.ServiceLocalStatus_Tags;
type Network = keyof typeof serviceRuntimeMock.ServiceNetworkStatus_Tags;
export type MutableStatus = { local: { tag: Local; inner?: unknown }; network: { tag: Network; inner?: unknown }; latestIdentityDiagnostic?: unknown };
/** A runtime status as the generated bindings return it. */
export function serviceStatus(local: Local = "Ready", network: Network = "Offline", generation = 1n): MutableStatus {
  const failure = { cause: { tag: "Network" }, retry: 0 };
  return {
    local: { tag: local, ...(local === "Failed" ? { inner: { cause: { tag: "Io" } } } : local === "Unresolved" ? { inner: failure } : {}) },
    network: { tag: network, ...(network === "Offline" ? {} : { inner: { generation, ...(network === "Failed" || network === "Unresolved" ? failure : {}) } }) },
  };
}
