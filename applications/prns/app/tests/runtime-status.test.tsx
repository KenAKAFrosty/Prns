import {
  describeFailure, localFailure, localLabel, networkActive, networkFailure, networkGeneration, networkLabel, released, structuralKey,
} from "../src/runtime/service-status";
import type { ServiceStatus } from "../src/runtime/service-status";
import {
  FIRST_SUPPORTED_INSTALLATION_FORMAT, UNSUPPORTED_INSTALLATION_CODE, alphaInstallationVersion, resetErrorMessage,
  unsupportedInstallationVersion,
} from "../src/runtime/bootstrap-errors";
import { parentRoute, routePattern } from "../src/navigation";
import { serviceStatus } from "./service-runtime-fixture";

jest.mock("expo-router", () => ({ useIsFocused: () => true, useFocusEffect: () => undefined }));
jest.mock("@prns/app-bindings", () => {
  const tags = { UnsupportedInstallation: "UnsupportedInstallation", StaleResetReview: "StaleResetReview", NotStarted: "NotStarted",
    StartInProgress: "StartInProgress", CleanupPending: "CleanupPending" };
  class MockBootstrapError extends Error {
    tag: string; inner: unknown;
    constructor(variant: string, inner: unknown = {}) { super(`AppBootstrapError.${variant}`); this.tag = variant; this.inner = inner; }
  }
  return {
    prns_service_runtime_uniffi: jest.requireActual("./service-runtime-fixture").serviceRuntimeMock,
    prns_chat_app: { AppBootstrapError_Tags: tags, AppBootstrapError: { instanceOf: (value: unknown) => value instanceof MockBootstrapError }, MockBootstrapError },
  };
});
const { MockBootstrapError } = jest.requireMock("@prns/app-bindings").prns_chat_app;
const status = (...args: Parameters<typeof serviceStatus>) => serviceStatus(...args) as unknown as ServiceStatus;

test("service status reads local storage and networking separately", () => {
  expect(localLabel(undefined)).toBe("Not opened");
  expect(localLabel(status("Ready"))).toBe("Open");
  expect(localLabel(status("Unresolved"))).toBe("Not fully closed");
  expect(networkLabel(status("Ready", "Ready"))).toBe("Running");
  expect(networkGeneration(status("Ready", "Ready", 7n))).toBe(7n);
  expect(networkGeneration(status("Ready", "Starting", 7n))).toBeUndefined();
  expect(released(status("Closed"))).toBe(true);
  expect(released(status("Failed"))).toBe(true);
  expect(released(status("Closing"))).toBe(false);
  expect(networkActive(status("Ready", "Offline"))).toBe(false);
  expect(networkActive(status("Ready", "Unresolved"))).toBe(true);
});

test("failures describe their cause and when only a restart releases them", () => {
  expect(localFailure(status("Ready"))).toBeUndefined();
  expect(localFailure(status("Failed"))).toBe("Saved data could not be opened (Io).");
  const stuck = serviceStatus("Ready", "Unresolved");
  (stuck.network.inner as { retry: number }).retry = 1;
  expect(networkFailure(stuck as unknown as ServiceStatus)).toBe("Networking did not finish stopping (Network). Restart the app to release it.");
  expect(describeFailure({ tag: "Io", inner: { message: "disk full" } })).toBe("Io: disk full");
});

test("an unchanged status has the same structural key, a changed one does not", () => {
  const first = { ...serviceStatus("Ready", "Ready", 2n), latestIdentityDiagnostic: { error: new Error("late") } };
  const same = { ...serviceStatus("Ready", "Ready", 2n), latestIdentityDiagnostic: { error: new Error("late") } };
  expect(structuralKey(first)).toBe(structuralKey(same));
  expect(structuralKey(first)).not.toBe(structuralKey(serviceStatus("Ready", "Ready", 3n)));
  expect(structuralKey({ hash: new Uint8Array([1]).buffer })).not.toBe(structuralKey({ hash: new Uint8Array([2]).buffer }));
});

test("data from an earlier alpha is recognised from a tagged error or the platform's rejection code", () => {
  expect(FIRST_SUPPORTED_INSTALLATION_FORMAT).toBe(3);
  expect(alphaInstallationVersion(new MockBootstrapError("UnsupportedInstallation", { version: 2 }))).toBe(2);
  const rejected = (code: string, message: string) => Object.assign(new Error(message), { code });
  const refused = (version: number) => rejected(UNSUPPORTED_INSTALLATION_CODE,
    `Saved data uses installation format ${version}, which this build cannot open`);
  expect(alphaInstallationVersion(refused(1))).toBe(1);
  expect(alphaInstallationVersion(refused(2))).toBe(2);
  expect(unsupportedInstallationVersion(refused(4))).toBe(4);
  expect(alphaInstallationVersion(refused(4))).toBeUndefined();
  // Only the module's code is trusted; the text of another start failure is not parsed.
  expect(alphaInstallationVersion(rejected("ERR_PRNS_START", "Saved data uses installation format 2, which this build cannot open"))).toBeUndefined();
  expect(alphaInstallationVersion(new Error("UnsupportedInstallation(version: 2)"))).toBeUndefined();
  expect(alphaInstallationVersion(rejected(UNSUPPORTED_INSTALLATION_CODE, "unexpected"))).toBeUndefined();
  expect(alphaInstallationVersion(new Error("disk full"))).toBeUndefined();
});

test("reset failures explain what to do next", () => {
  expect(resetErrorMessage(new MockBootstrapError("StaleResetReview"))).toMatch(/Review the reset again/);
  expect(resetErrorMessage(new MockBootstrapError("CleanupPending"))).toMatch(/not finished closing/);
  expect(resetErrorMessage(new Error("plain"))).toBe("plain");
});

test("the shell's back route comes from the matched route, not the address", () => {
  expect(routePattern(["(tabs)", "conversations", "group", "[group]", "invite"])).toBe("conversations/group/[group]/invite");
  const group = "ab".repeat(32);
  expect(parentRoute("conversations/group/[group]/invite", group)).toEqual({ path: "/conversations/group/[group]", label: "Conversation", group });
  expect(parentRoute("conversations/group/[group]/invite", "not-a-group")).toEqual({ path: "/conversations", label: "Conversations" });
  expect(parentRoute("conversations", undefined)).toBeUndefined();
  expect(parentRoute("more/identities/[identity]", undefined)).toEqual({ path: "/more/identities", label: "Identities" });
  expect(parentRoute("nodes/phone", undefined)).toEqual({ path: "/nodes", label: "Nodes" });
});
