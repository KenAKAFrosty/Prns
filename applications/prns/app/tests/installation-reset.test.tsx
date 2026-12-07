import { Text, Button, View } from "react-native";
import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { prns_chat_app as app } from "@prns/app-bindings";
import * as platform from "@prns/app-platform";
import { clearAppPresentation, clearPresentationResetPending, markPresentationResetPending } from "../src/runtime/reset-presentation";
import { useInstallationReset } from "../src/runtime/installation-reset";
jest.mock("@prns/app-bindings", () => {
  const tags = { NotStarted: "NotStarted", StaleResetReview: "StaleResetReview", StartInProgress: "StartInProgress", CleanupPending: "CleanupPending" };
  class BootstrapError extends Error { tag: string; constructor(variant: string) { super(`AppBootstrapError.${variant}`); this.tag = variant; } }
  return { prns_chat_app: { appPrepareReset: jest.fn(), appReset: jest.fn(), appShutdown: jest.fn(), AppBootstrapError_Tags: tags,
    AppBootstrapError: { instanceOf: (value: unknown) => value instanceof BootstrapError }, BootstrapError } };
});
jest.mock("@prns/app-platform", () => ({ installationPresent: jest.fn(), prepareReset: jest.fn(), stop: jest.fn(), resetPreferences: jest.fn() }));
jest.mock("../src/runtime/reset-presentation", () => ({ clearAppPresentation: jest.fn(), markPresentationResetPending: jest.fn(), clearPresentationResetPending: jest.fn() }));
const bootstrapError = (tag: string) => new (app as unknown as { BootstrapError: new (tag: string) => Error }).BootstrapError(tag);
const block = jest.fn();
const unblock = jest.fn();
const finished = jest.fn();
let deletionStarted = false;
const exact: app.AppResetReviewLike = { deletionStarted: () => deletionStarted };
const wait = jest.fn();
function Probe({ pending = false }: { pending?: boolean }) {
  const reset = useInstallationReset(pending, block, unblock, finished);
  return <View><Text>{reset.state.error}</Text><Text>{reset.state.localDeleted ? "Native deleted" : "Native present"}</Text>
    <Text>{reset.state.pending ? "Reset pending" : "No reset pending"}</Text><Text>{reset.state.reviewed ? "Reviewed" : "Not reviewed"}</Text>
    <Button title="Review" onPress={() => { void reset.prepare(); }} />
    <Button title="Confirm" onPress={() => { void reset.confirm(); }} />
    <Button title="Cleanup" onPress={() => { void reset.resumeCleanup(); }} /></View>;
}
async function reviewAndConfirm() {
  await render(<Probe />);
  await act(async () => { await fireEvent.press(screen.getByText("Review")); });
  await act(async () => { await fireEvent.press(screen.getByText("Confirm")); });
}
beforeEach(() => {
  jest.resetAllMocks();
  deletionStarted = false;
  jest.mocked(app.appPrepareReset).mockReturnValue(exact);
  jest.mocked(app.appShutdown).mockReturnValue({ wait });
  wait.mockResolvedValue(undefined);
  jest.mocked(platform.prepareReset).mockResolvedValue();
  jest.mocked(platform.stop).mockResolvedValue();
  jest.mocked(platform.resetPreferences).mockResolvedValue();
  jest.mocked(platform.installationPresent).mockResolvedValue(false);
  jest.mocked(app.appReset).mockImplementation(async () => { deletionStarted = true; });
  jest.mocked(markPresentationResetPending).mockResolvedValue();
  jest.mocked(clearPresentationResetPending).mockResolvedValue();
  jest.mocked(clearAppPresentation).mockResolvedValue();
});

test("review has no deletion; explicit confirmation drains native before clearing presentation", async () => {
  const order: string[] = [];
  jest.mocked(platform.stop).mockImplementation(async () => { order.push("stop"); });
  wait.mockImplementation(async () => { order.push("shutdown"); });
  jest.mocked(markPresentationResetPending).mockImplementation(async () => { order.push("marker"); });
  jest.mocked(app.appReset).mockImplementation(async () => { deletionStarted = true; order.push("native"); });
  jest.mocked(platform.resetPreferences).mockImplementation(async () => { order.push("preferences"); });
  jest.mocked(clearAppPresentation).mockImplementation(async () => { order.push("presentation"); });
  await render(<Probe />);
  await act(async () => { await fireEvent.press(screen.getByText("Review")); });
  expect(app.appReset).not.toHaveBeenCalled();
  expect(platform.prepareReset).toHaveBeenCalledTimes(1);
  await act(async () => { await fireEvent.press(screen.getByText("Confirm")); });
  expect(app.appReset).toHaveBeenCalledWith(exact);
  expect(order).toEqual(["stop", "shutdown", "marker", "native", "preferences", "presentation"]);
  expect(unblock).not.toHaveBeenCalled();
  expect(finished).toHaveBeenCalledTimes(1);
});

test("an uncertain reset-marker write never starts native deletion and lifts the fence", async () => {
  jest.mocked(markPresentationResetPending).mockRejectedValueOnce(new Error("Marker reply lost"));
  await reviewAndConfirm();
  expect(block).toHaveBeenCalledTimes(1);
  expect(app.appReset).not.toHaveBeenCalled();
  expect(clearPresentationResetPending).toHaveBeenCalledTimes(1);
  expect(unblock).toHaveBeenCalledTimes(1);
  expect(screen.getByText(/Marker reply lost.*Nothing was deleted/)).toBeTruthy();
  expect(screen.getByText("No reset pending")).toBeTruthy();
  await act(async () => { await fireEvent.press(screen.getByText("Confirm")); });
  expect(app.appReset).toHaveBeenCalledWith(exact);
  expect(finished).toHaveBeenCalledTimes(1);
});

test("a runtime that never started has nothing to close", async () => {
  jest.mocked(app.appShutdown).mockImplementation(() => { throw bootstrapError("NotStarted"); });
  await reviewAndConfirm();
  expect(app.appReset).toHaveBeenCalledWith(exact);
  expect(finished).toHaveBeenCalledTimes(1);
});

test("a failed shutdown marks nothing and deletes nothing", async () => {
  wait.mockRejectedValueOnce(new Error("Still closing"));
  await reviewAndConfirm();
  expect(markPresentationResetPending).not.toHaveBeenCalled();
  expect(app.appReset).not.toHaveBeenCalled();
  expect(unblock).toHaveBeenCalledTimes(1);
  expect(screen.getByText(/Still closing/)).toBeTruthy();
});

test("a reset that removed no file clears the marker and keeps the data usable", async () => {
  jest.mocked(app.appReset).mockRejectedValueOnce(bootstrapError("StaleResetReview"));
  await reviewAndConfirm();
  expect(markPresentationResetPending).toHaveBeenCalledTimes(1);
  expect(clearPresentationResetPending).toHaveBeenCalledTimes(1);
  expect(unblock).toHaveBeenCalledTimes(1);
  expect(finished).not.toHaveBeenCalled();
  expect(screen.getByText(/changed after it was reviewed.*Nothing was deleted/)).toBeTruthy();
  // A stale review cannot be confirmed again.
  expect(screen.getByText("Not reviewed")).toBeTruthy();
});

test("a reset that started deleting keeps the marker and the fence", async () => {
  jest.mocked(app.appReset).mockImplementationOnce(async () => { deletionStarted = true; throw new Error("Disk failed"); });
  await reviewAndConfirm();
  expect(clearPresentationResetPending).not.toHaveBeenCalled();
  expect(unblock).not.toHaveBeenCalled();
  expect(screen.getByText("Reset pending")).toBeTruthy();
  expect(screen.getByText("Disk failed")).toBeTruthy();
  expect(clearAppPresentation).not.toHaveBeenCalled();
});

test("preference cleanup retries without replaying native deletion", async () => {
  jest.mocked(platform.resetPreferences).mockRejectedValueOnce(new Error("Service still releasing"));
  await render(<Probe />);
  await act(async () => { await fireEvent.press(screen.getByText("Review")); });
  await act(async () => { await fireEvent.press(screen.getByText("Confirm")); });
  expect(screen.getByText("Native deleted")).toBeTruthy();
  await act(async () => { await fireEvent.press(screen.getByText("Cleanup")); });
  expect(app.appReset).toHaveBeenCalledTimes(1);
  expect(finished).toHaveBeenCalledTimes(1);
});

test("pending reset after reload requires fresh review when native data remains", async () => {
  jest.mocked(platform.installationPresent).mockResolvedValue(true);
  await render(<Probe pending />);
  expect(app.appReset).not.toHaveBeenCalled();
  expect(clearAppPresentation).not.toHaveBeenCalled();
  expect(finished).not.toHaveBeenCalled();
});

test("pending reset after reload resumes only cleanup when native data is absent", async () => {
  await render(<Probe pending />);
  expect(app.appPrepareReset).not.toHaveBeenCalled();
  expect(app.appReset).not.toHaveBeenCalled();
  expect(clearAppPresentation).toHaveBeenCalledTimes(1);
  expect(finished).toHaveBeenCalledTimes(1);
});
