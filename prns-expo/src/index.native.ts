import * as C from "personal-rns/contract";
import type * as R from "personal-rns/remote-control";
import * as RA from "./generated/remote-control-adapter.generated";
import * as N from "./bindings.native";
import * as A from "./generated/host-adapter.generated";
import { PrnsExpoError } from "./errors";
import { HostEventIterator } from "./stream";

export * from "personal-rns/contract";
export type * from "personal-rns/remote-control";
export { PrnsExpoError, type PrnsExpoErrorKind } from "./errors";
export { defaultStoragePath } from "./platform.native";
export { HostEventIterator } from "./stream";
export type { RemoteControlOperations } from "./generated/remote-control-adapter.generated";

type CoreResourceAvailable = Extract<C.ApplicationEvent, { readonly tag: "ResourceAvailable" }>;
/** `ResourceAvailable` with a resource that can be discarded without reading it. */
export type ResourceAvailableEvent = {
  readonly tag: "ResourceAvailable";
  readonly data: Omit<CoreResourceAvailable["data"], "resource"> & { readonly resource: ReceivedResource };
};
export type HostApplicationEvent =
  | Exclude<C.ApplicationEvent, { readonly tag: "ResourceAvailable" }>
  | ResourceAvailableEvent
  | { readonly tag: "RemoteControl"; readonly data: R.RemoteControlHostRemoteControlEvent };

const RESOURCE_CHUNK_BYTES = 64 * 1024;

type Closable = { close(): void };

/** A command/query lease. It cannot stop a host owned by native composition. */
export class HostClient {
  readonly #native: N.HostClientHandle;
  readonly remoteControl: RA.RemoteControlOperations;
  readonly #leases = new Set<Closable>();
  // A remote peer decides how many resources arrive, so the client must not pin
  // them: release() closes those still alive and the collector frees the rest.
  readonly #resources = new Set<WeakRef<ReceivedResource>>();
  readonly #collected = new FinalizationRegistry<WeakRef<ReceivedResource>>((reference) => { this.#resources.delete(reference); });
  #released = false;

  constructor(host: N.HostClientHandleLike) {
    if (!(host instanceof N.HostClientHandle)) throw new PrnsExpoError("UnexpectedNativeObject", "Expected a generated PRNS HostClientHandle object");
    this.#native = host;
    this.remoteControl = RA.bindRemoteControlOperations(() => this.#requireOpen());
  }
  #requireOpen(): N.HostClientHandle {
    if (this.#released) throw new PrnsExpoError("ClientReleased", "Host client released");
    return this.#native;
  }
  #track<Lease extends Closable>(lease: Lease): Lease {
    this.#leases.add(lease);
    return lease;
  }
  #untrack(lease: Closable): void { this.#leases.delete(lease); }
  #remember(resource: ReceivedResource): WeakRef<ReceivedResource> {
    const reference = new WeakRef(resource);
    this.#resources.add(reference);
    this.#collected.register(resource, reference, reference);
    return reference;
  }
  #forget(reference: WeakRef<ReceivedResource>): void {
    this.#resources.delete(reference);
    this.#collected.unregister(reference);
  }

  async execute(command: C.HostCommand, options?: { signal: AbortSignal }): Promise<C.CommandSettlement> {
    return A.liftCommandSettlement(await this.#requireOpen().execute(A.lowerHostCommand(command), options));
  }
  async remoteControlExchange(linkId: C.LinkId, request: R.RemoteControlRequest, options?: { signal: AbortSignal }): Promise<R.RemoteControlExchangeSettlement> {
    return RA.liftRemoteControlExchangeSettlement(await this.#requireOpen().remoteControlExchange(linkId, RA.lowerRemoteControlRequest(request), options));
  }
  async remoteControlTargetExchange(target: C.IdentityHash, request: R.RemoteControlRequest, options?: { signal: AbortSignal }): Promise<R.RemoteControlExchangeSettlement> {
    return RA.liftRemoteControlExchangeSettlement(await this.#requireOpen().remoteControlTargetExchange(target, RA.lowerRemoteControlRequest(request), options));
  }
  async snapshot(options?: { signal: AbortSignal }): Promise<C.HostSnapshot> {
    return A.liftHostSnapshot(await this.#requireOpen().snapshot(options));
  }
  lifecycle(): C.LifecycleSnapshot { return A.liftLifecycleSnapshot(this.#requireOpen().lifecycle()); }
  identityHash(): C.IdentityHash { return C.identityHash(this.#requireOpen().identityHash()); }
  destinationHashes(): readonly C.DestinationHash[] { return this.#requireOpen().destinationHashes().map(C.destinationHash); }

  applicationEvents(options: { signal?: AbortSignal } = {}): AsyncIterableIterator<HostApplicationEvent> {
    // An already-aborted signal closes the iterator inside its constructor.
    let stream: HostEventIterator<N.HostEvent, HostApplicationEvent> | undefined;
    stream = new HostEventIterator(
      nativeLane(this.#requireOpen().applicationEvents()),
      (value) => this.#liftApplicationEvent(value),
      options.signal,
      () => { if (stream !== undefined) this.#untrack(stream); },
    );
    return stream.closed ? stream : this.#track(stream);
  }
  #liftApplicationEvent(value: N.HostEvent): HostApplicationEvent {
    if (value.tag === N.HostEvent_Tags.RemoteControl) return { tag: "RemoteControl", data: RA.liftRemoteControlHostRemoteControlEvent(value.inner.event) };
    if (value.tag !== N.HostEvent_Tags.Application) throw new PrnsExpoError("UnexpectedEvent", "Unexpected diagnostic in application lane");
    let received: ReceivedResource | undefined;
    const event = A.liftApplicationEvent(value.inner.event, (descriptor) => {
      const reader = value.inner.resource;
      if (reader === undefined) throw new PrnsExpoError("MissingResourceReader", "Resource event has no native reader");
      let reference: WeakRef<ReceivedResource> | undefined;
      received = new ReceivedResource(reader, descriptor.totalBytes, () => { if (reference !== undefined) this.#forget(reference); });
      reference = this.#remember(received);
      return received;
    });
    if (event.tag !== "ResourceAvailable") return event;
    if (received === undefined) throw new PrnsExpoError("MissingResourceReader", "Resource event has no native reader");
    return { tag: "ResourceAvailable", data: { ...event.data, resource: received } };
  }
  diagnostics(options: { signal?: AbortSignal } = {}): AsyncIterableIterator<C.DiagnosticEvent> {
    let stream: HostEventIterator<N.HostEvent, C.DiagnosticEvent> | undefined;
    stream = new HostEventIterator(
      nativeLane(this.#requireOpen().diagnostics()),
      (value) => {
        if (value.tag !== N.HostEvent_Tags.Diagnostic) throw new PrnsExpoError("UnexpectedEvent", "Unexpected application event in diagnostic lane");
        return A.liftDiagnosticEvent(value.inner.event);
      },
      options.signal,
      () => { if (stream !== undefined) this.#untrack(stream); },
    );
    return stream.closed ? stream : this.#track(stream);
  }
  beginResourceUpload(linkId: C.LinkId, totalBytes: bigint, options: {
    metadata?: Uint8Array; compression?: C.ResourceCompression;
  } = {}): ResourceUpload {
    const upload: ResourceUpload = new ResourceUpload(this.#requireOpen().beginResourceUpload(
      linkId, totalBytes, options.metadata, A.lowerResourceCompression(options.compression ?? { tag: "Auto", data: undefined }),
    ), () => { this.#untrack(upload); });
    return this.#track(upload);
  }
  /**
   * Closes this lease's streams, uploads and received resources; a read in progress
   * then fails with `ResourceClosed`. Every lease is closed even if one fails, and
   * the first failure is thrown afterwards as `ReleaseFailed`. A borrowed client
   * never stops the host.
   */
  release(): void {
    if (this.#released) return;
    this.#released = true;
    const leases: Closable[] = [...this.#leases];
    for (const reference of this.#resources) {
      const resource = reference.deref();
      if (resource !== undefined) leases.push(resource);
    }
    let failure: { readonly cause: unknown } | undefined;
    try {
      for (const lease of leases) {
        try {
          lease.close();
        } catch (cause) {
          failure ??= { cause };
        }
      }
    } finally {
      this.#leases.clear();
      this.#resources.clear();
      this.#native.uniffiDestroy();
    }
    if (failure !== undefined) throw new PrnsExpoError("ReleaseFailed", "A lease failed to close while releasing the host client", failure);
  }
}

/** Only a caller that opens a session receives shutdown authority. */
export class OwnedHostSession {
  readonly host: HostClient;
  readonly #native: N.HostSession;
  #stop: Promise<void> | undefined;
  constructor(session: N.HostSessionLike) {
    if (!(session instanceof N.HostSession)) throw new PrnsExpoError("UnexpectedNativeObject", "Expected a generated PRNS HostSession object");
    this.#native = session;
    this.host = new HostClient(session.client());
  }
  stop(): Promise<void> {
    this.#stop ??= this.#native.stop().then(() => { this.#dispose(); }, (error: unknown) => {
      if (error instanceof N.BindingError.Backend) {
        // The stop binding reports Backend only after native shutdown has joined.
        // Keep its settled failure, but release leases just as on successful stop.
        try {
          this.#dispose();
        } catch {
          // The settled stop failure is the one the caller needs.
        }
      } else {
        // Unavailable ownership or a transport failure does not prove completion.
        this.#stop = undefined;
      }
      throw error;
    });
    return this.#stop;
  }
  #dispose(): void {
    try {
      this.host.release();
    } finally {
      this.#native.uniffiDestroy();
    }
  }
  close(): Promise<void> { return this.stop(); }
}

export async function openHost(config: C.HostConfig, options: { remoteControl?: R.RemoteControlHostRemoteControlConfig } = {}): Promise<OwnedHostSession> {
  const hostConfig = A.lowerHostConfig(config);
  return new OwnedHostSession(await (options.remoteControl === undefined
    ? N.openHost(hostConfig)
    : N.openHostWithRemoteControl(hostConfig, RA.lowerRemoteControlHostRemoteControlConfig(options.remoteControl))));
}

/** Native extensions return the shared SDK's Host object through external types. */
export function borrowHost(host: N.HostClientHandleLike): HostClient { return new HostClient(host); }
export function backendInfo(): C.BackendInfo { return A.liftBackendInfo(N.backendInfo()); }

/**
 * A received resource whose bytes already sit in native memory. Read it with
 * `claim()` or free it with `discard()`. The client does not keep it alive:
 * one the app drops is freed by the collector, and `HostClient.release()`
 * closes the rest.
 */
export class ReceivedResource implements C.ResourceStream {
  readonly totalBytes: bigint;
  readonly #native: N.ResourceReader;
  readonly #onClose: () => void;
  #claimed = false;
  #closed = false;
  #finished = false;
  constructor(reader: N.ResourceReaderLike, totalBytes: bigint, onClose: () => void) {
    if (!(reader instanceof N.ResourceReader)) throw new PrnsExpoError("UnexpectedNativeObject", "Expected a generated PRNS ResourceReader object");
    this.#native = reader;
    this.totalBytes = totalBytes;
    this.#onClose = onClose;
  }
  /**
   * Throws `ResourceClosed` after `discard()` or client release; a second claim is
   * `AlreadyClaimed`. If `discard()`, client release or session stop closes the
   * resource before the read reaches its end, the next `next()` throws
   * `ResourceClosed` instead of ending early.
   */
  claim(): ReturnType<C.ResourceStream["claim"]> {
    if (this.#closed && !this.#claimed) throw new PrnsExpoError("ResourceClosed", "Received resource was discarded or its client released");
    if (this.#claimed) return { tag: "AlreadyClaimed", data: { lane: "Resource" } };
    this.#claimed = true;
    const resource = this;
    return { tag: "Claimed", data: {
      [Symbol.asyncIterator]() { return this; },
      async next() {
        if (resource.#finished) return { done: true, value: undefined };
        if (resource.#closed) throw new PrnsExpoError("ResourceClosed", "Received resource was closed before it was read to the end");
        const bytes = resource.#native.readChunk(RESOURCE_CHUNK_BYTES);
        if (bytes === undefined) {
          resource.#finish();
          return { done: true, value: undefined };
        }
        return { done: false, value: bytes };
      },
      async return() { resource.#finish(); return { done: true, value: undefined }; },
    } };
  }
  discard(): void { this.close(); }
  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    try {
      this.#native.closeReader();
    } finally {
      this.#native.uniffiDestroy();
      this.#onClose();
    }
  }
  #finish(): void {
    if (this.#closed) return;
    this.#finished = true;
    this.close();
  }
}

export class ResourceUpload {
  readonly #native: N.ResourceUpload;
  readonly #onClose: () => void;
  #closed = false;
  constructor(upload: N.ResourceUploadLike, onClose: () => void) {
    if (!(upload instanceof N.ResourceUpload)) throw new PrnsExpoError("UnexpectedNativeObject", "Expected a generated PRNS ResourceUpload object");
    this.#native = upload;
    this.#onClose = onClose;
  }
  writeChunk(bytes: Uint8Array, options?: { signal: AbortSignal }): Promise<void> {
    if (this.#closed) return Promise.reject(new PrnsExpoError("UploadClosed", "Resource upload closed"));
    return this.#native.writeChunk(bytes, options);
  }
  async finish(options?: { signal: AbortSignal }): Promise<C.CommandSettlement> {
    if (this.#closed) throw new PrnsExpoError("UploadClosed", "Resource upload closed");
    const settlement = A.liftCommandSettlement(await this.#native.finish(options));
    this.#closed = true;
    this.#native.uniffiDestroy();
    this.#onClose();
    return settlement;
  }
  abort(): void {
    if (this.#closed) return;
    this.#closed = true;
    try {
      this.#native.abort();
    } finally {
      this.#native.uniffiDestroy();
      this.#onClose();
    }
  }
  close(): void { this.abort(); }
}

function nativeLane(stream: N.EventStreamLike) {
  if (!(stream instanceof N.EventStream)) throw new PrnsExpoError("UnexpectedNativeObject", "Expected a generated PRNS EventStream object");
  return {
    ready: (options?: { signal: AbortSignal }) => stream.ready(options),
    tryNext: () => stream.tryNext(),
    close: () => {
      try {
        stream.closeStream();
      } finally {
        stream.uniffiDestroy();
      }
    },
  };
}
