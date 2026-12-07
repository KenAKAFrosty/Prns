import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { prns_chat_app as app } from "@prns/app-bindings";
import * as platform from "@prns/app-platform";
import { clearAppPresentation, clearPresentationResetPending, markPresentationResetPending } from "./reset-presentation";
import { isBootstrapError, resetErrorMessage } from "./bootstrap-errors";

export type ResetState = {
  busy: boolean; reviewed: boolean; pending: boolean; localDeleted: boolean; error?: string | undefined;
};
const idle: ResetState = { busy: false, reviewed: false, pending: false, localDeleted: false };

/** Close the runtime and wait until it has released its files. A process that
 * never started one has nothing to close. */
export async function closeRuntime(): Promise<void> {
  let close: ReturnType<typeof app.appShutdown>;
  try { close = app.appShutdown(); }
  catch (cause) {
    if (isBootstrapError(cause, app.AppBootstrapError_Tags.NotStarted)) return;
    throw cause;
  }
  await close.wait();
}

/** The opaque native review stays with the installation, across route changes.
 * After reload, only nondestructive cleanup may resume without a fresh review.
 * `block` fences new starts; `unblock` lifts the fence after a reset that
 * removed nothing. */
export function useInstallationReset(pending: boolean, block: () => void, unblock: () => void, finished: () => void) {
  const [state, setState] = useState<ResetState>(idle);
  const review = useRef<app.AppResetReviewLike | undefined>(undefined);
  const flight = useRef(false);
  const deleted = useRef(false);
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const publish = (value: ResetState) => { if (mounted.current) setState(value); };
  const cleanup = useCallback(async () => {
    await platform.resetPreferences();
    await clearAppPresentation();
    deleted.current = false;
    if (mounted.current) { setState(idle); finished(); }
  }, [finished]);
  const prepare = useCallback(async () => {
    if (flight.current) return;
    flight.current = true;
    setState((previous) => ({ ...previous, busy: true, error: undefined }));
    try {
      await platform.prepareReset();
      review.current = app.appPrepareReset();
      setState({ busy: false, reviewed: true, pending, localDeleted: false });
    } catch (cause) { setState({ busy: false, reviewed: false, pending, localDeleted: false, error: resetErrorMessage(cause) }); }
    finally { flight.current = false; }
  }, [pending]);
  const confirm = useCallback(async () => {
    if (flight.current || review.current === undefined) return;
    const exact = review.current;
    flight.current = true;
    publish({ busy: true, reviewed: true, pending: true, localDeleted: false });
    try {
      block();
      await platform.stop();
      await closeRuntime();
      // Marked only once nothing can write to the installation, and before any
      // file is removed: a reload then finishes the reset instead of opening it.
      await markPresentationResetPending();
      await app.appReset(exact);
      deleted.current = true; review.current = undefined;
      publish({ busy: true, reviewed: false, pending: true, localDeleted: true });
      await cleanup();
    } catch (cause) {
      const message = resetErrorMessage(cause);
      if (!deleted.current && !exact.deletionStarted()) {
        // Nothing was removed, so the saved data is intact and can be opened again.
        if (isBootstrapError(cause, app.AppBootstrapError_Tags.StaleResetReview)) review.current = undefined;
        try {
          await clearPresentationResetPending();
          unblock();
          publish({ busy: false, reviewed: review.current !== undefined, pending: false, localDeleted: false,
            error: `${message} Nothing was deleted. Open the saved installation to keep using it.` });
        } catch (marker) {
          publish({ busy: false, reviewed: review.current !== undefined, pending: true, localDeleted: false, error: resetErrorMessage(marker) });
        }
      } else {
        publish({ busy: false, reviewed: review.current !== undefined, pending: true, localDeleted: deleted.current, error: message });
      }
    } finally { flight.current = false; }
  }, [block, unblock, cleanup]);
  const resumeCleanup = useCallback(async () => {
    if (flight.current) return;
    flight.current = true;
    publish({ busy: true, reviewed: false, pending: true, localDeleted: true });
    try {
      // This is also the reload check: never infer deletion from a stale UI flag.
      if (await platform.installationPresent()) throw new Error("Saved native data is still present. Review and confirm reset again before deleting it.");
      deleted.current = true;
      await platform.stop();
      await cleanup();
    } catch (cause) {
      publish({ busy: false, reviewed: false, pending: true, localDeleted: deleted.current, error: resetErrorMessage(cause) });
    } finally { flight.current = false; }
  }, [cleanup]);
  useEffect(() => {
    if (!pending || flight.current) return;
    let cancelled = false;
    void platform.installationPresent().then((present) => {
      if (cancelled || flight.current) return;
      if (present) setState({ busy: false, reviewed: false, pending: true, localDeleted: false });
      else void resumeCleanup();
    }).catch((cause: unknown) => { if (!cancelled) setState({ busy: false, reviewed: false, pending: true, localDeleted: false, error: resetErrorMessage(cause) }); });
    return () => { cancelled = true; };
  }, [pending, resumeCleanup]);
  const cancel = useCallback(() => {
    if (!flight.current && !pending) { review.current = undefined; setState(idle); }
  }, [pending]);
  return useMemo(() => ({ state, prepare, confirm, resumeCleanup, cancel }), [state, prepare, confirm, resumeCleanup, cancel]);
}
