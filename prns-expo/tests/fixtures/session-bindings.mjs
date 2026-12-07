// Generated-object test doubles keep the production JS ownership wrapper intact.
export const BindingError = {
  Backend: class Backend extends Error {},
  OwnershipUnavailable: class OwnershipUnavailable extends Error {},
};

export const HostEvent_Tags = { Application: 'Application', Diagnostic: 'Diagnostic', RemoteControl: 'RemoteControl' };

export class EventStream {
  closed = 0;
  destroyed = 0;
  constructor(events = []) { this.events = events; }
  ready() { return Promise.resolve(this.events.length > 0); }
  tryNext() { return this.events.shift(); }
  closeStream() { this.closed++; }
  uniffiDestroy() { this.destroyed++; }
}

export class ResourceReader {
  closed = 0;
  destroyed = 0;
  constructor(chunks) { this.chunks = chunks; }
  readChunk() { return this.chunks.shift(); }
  closeReader() { this.closed++; }
  uniffiDestroy() { this.destroyed++; }
}

export class ResourceUpload {
  aborted = 0;
  destroyed = 0;
  written = [];
  abort() { this.aborted++; }
  writeChunk(bytes) { this.written.push(bytes); return Promise.resolve(); }
  finish() { return Promise.resolve({ tag: 'Delivered' }); }
  uniffiDestroy() { this.destroyed++; }
}

export class HostClientHandle {
  destroyed = 0;
  stream = new EventStream();
  diagnosticStream = new EventStream();
  upload = new ResourceUpload();
  applicationEvents() { return this.stream; }
  diagnostics() { return this.diagnosticStream; }
  beginResourceUpload() { return this.upload; }
  lifecycle() { return { state: 'Running' }; }
  uniffiDestroy() { this.destroyed++; }
}

export class HostSession {
  destroyed = 0;
  stops = 0;
  handle = new HostClientHandle();
  constructor(stop) { this.onStop = stop; }
  client() { return this.handle; }
  stop() { this.stops++; return this.onStop(); }
  uniffiDestroy() { this.destroyed++; }
}
