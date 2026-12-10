import { prns_chat_app as app } from "@prns/app-bindings";

/** The first installation format this build opens. Earlier formats were
 * written by PRNS Chat alpha builds and cannot be migrated. */
export const FIRST_SUPPORTED_INSTALLATION_FORMAT = 3;

function tagged(cause: unknown): app.AppBootstrapError | undefined {
  return typeof cause === "object" && cause !== null && app.AppBootstrapError.instanceOf(cause) ? cause : undefined;
}
export function isBootstrapError(cause: unknown, tag: app.AppBootstrapError_Tags): boolean {
  return tagged(cause)?.tag === tag;
}

/** The code the platform module rejects a start with when the saved data was
 * written by another app build. Its message, written by the module, is
 * "Saved data uses installation format N, which this build cannot open". */
export const UNSUPPORTED_INSTALLATION_CODE = "ERR_PRNS_UNSUPPORTED_INSTALLATION";
const moduleMessage = /^Saved data uses installation format (\d+),/;

/** The installation format a start was refused for, if the error says so. */
export function unsupportedInstallationVersion(cause: unknown): number | undefined {
  const error = tagged(cause);
  if (error?.tag === app.AppBootstrapError_Tags.UnsupportedInstallation) return error.inner.version;
  if (typeof cause !== "object" || cause === null || (cause as { code?: unknown }).code !== UNSUPPORTED_INSTALLATION_CODE) {
    return undefined;
  }
  const text = (cause as { message?: unknown }).message;
  const match = typeof text === "string" ? moduleMessage.exec(text) : null;
  const version = match === null ? undefined : Number(match[1]);
  return version !== undefined && Number.isSafeInteger(version) ? version : undefined;
}
/** The format of saved data written by an earlier alpha, which this build cannot open. */
export function alphaInstallationVersion(cause: unknown): number | undefined {
  const version = unsupportedInstallationVersion(cause);
  return version !== undefined && version < FIRST_SUPPORTED_INSTALLATION_FORMAT ? version : undefined;
}

/** A message for a failed reset step. */
export function resetErrorMessage(cause: unknown): string {
  switch (tagged(cause)?.tag) {
    case app.AppBootstrapError_Tags.StaleResetReview: return "The saved data changed after it was reviewed. Review the reset again.";
    case app.AppBootstrapError_Tags.StartInProgress: return "PRNS Chat is opening or resetting the saved data. Try again in a moment.";
    case app.AppBootstrapError_Tags.CleanupPending: return "The earlier session has not finished closing. Try again in a moment.";
    case app.AppBootstrapError_Tags.NotStarted: return "No saved data was found to reset.";
    default: return cause instanceof Error ? cause.message : String(cause);
  }
}
