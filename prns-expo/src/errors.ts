export type PrnsExpoErrorKind =
  | "ClientReleased"
  | "ReleaseFailed"
  | "UploadClosed"
  | "ResourceClosed"
  | "ConcurrentNext"
  | "UnexpectedEvent"
  | "MissingResourceReader"
  | "UnexpectedNativeObject"
  | "NativeImageMismatch"
  | "RuntimeUnpatched"
  | "HostContractMismatch"
  | "RemoteControlContractMismatch";

/** Every failure raised by the SDK wrapper itself; generated bindings keep their own typed errors. */
export class PrnsExpoError extends Error {
  readonly kind: PrnsExpoErrorKind;

  constructor(kind: PrnsExpoErrorKind, message: string, options: { readonly cause?: unknown } = {}) {
    super(message);
    this.name = "PrnsExpoError";
    this.kind = kind;
    if ("cause" in options) this.cause = options.cause;
  }
}
