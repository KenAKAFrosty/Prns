/** How often a visible screen re-reads native state that offers no change
 * notification. Callers poll only while their route is focused and the app is
 * in the foreground. */
export const SCREEN_REFRESH_MS = 2_000;
