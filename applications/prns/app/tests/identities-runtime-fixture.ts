// Shapes of the generated identity announcement types, for tests that mock
// `@prns/app-bindings`. Babel strips the types, so only the runtime shape matters.
class Manual { readonly tag = "Manual"; }
class Every {
  readonly tag = "Every";
  readonly inner: readonly [bigint];
  constructor(millis: bigint) { this.inner = [millis]; }
}

export const identitiesRuntimeMock = {
  IdentityManualAnnounce_Tags: { Queued: "Queued", Throttled: "Throttled", Disabled: "Disabled" },
  IdentityAnnounceInterval_Tags: { Manual: "Manual", Every: "Every" },
  IdentityAnnounceInterval: { Manual, Every },
};
export type AnnounceSettings = { interval: Manual | Every };
export const manual = (): AnnounceSettings => ({ interval: new Manual() });
export const every = (millis: bigint): AnnounceSettings => ({ interval: new Every(millis) });
