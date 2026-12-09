import assert from 'node:assert/strict';
import test from 'node:test';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import * as N from './fixtures/session-bindings.mjs';
import { wrapper } from './fixtures/wrapper.mjs';

const { OwnedHostSession, ReceivedResource, borrowHost } = wrapper;

const chunk = value => new Uint8Array([value]);

const resourceEvent = reader => ({ tag: N.HostEvent_Tags.Application, inner: {
  event: { tag: 'ResourceAvailable', linkId: 'link', resource: { totalBytes: 2n } }, resource: reader,
} });

function receiving(chunks) {
  const handle = new N.HostClientHandle();
  const reader = new N.ResourceReader(chunks);
  handle.stream = new N.EventStream([resourceEvent(reader)]);
  return { client: borrowHost(handle), handle, reader };
}

setFlagsFromString('--expose-gc');
const collectGarbage = runInNewContext('gc');

async function collected(reference) {
  for (let attempt = 0; attempt < 10 && reference.deref() !== undefined; attempt++) {
    await new Promise(resolve => setImmediate(resolve));
    collectGarbage();
  }
  return reference.deref() === undefined;
}

async function firstEvent(client) {
  const { value } = await client.applicationEvents().next();
  return value;
}

test('releasing a borrowed client closes its leases and leaves the session running', async () => {
  const native = new N.HostSession(() => Promise.resolve());
  const session = new OwnedHostSession(native);
  const handle = new N.HostClientHandle();
  const borrowed = borrowHost(handle);
  borrowed.applicationEvents();
  borrowed.release();
  borrowed.release();
  assert.deepEqual([handle.destroyed, handle.stream.closed, handle.stream.destroyed], [1, 1, 1]);
  assert.deepEqual([native.stops, native.destroyed, native.handle.destroyed], [0, 0, 0]);
  assert.deepEqual(session.host.lifecycle(), { state: 'Running' });
  session.host.release();
  assert.deepEqual([native.stops, native.destroyed], [0, 0]);
});

test('a received resource is lifted with its reader and read to completion once', async () => {
  const { client, reader } = receiving([chunk(1), chunk(2)]);
  const event = await firstEvent(client);
  assert.deepEqual(Object.keys(event.data), ['linkId', 'resource']);
  assert.equal(event.data.linkId, 'link');
  assert(event.data.resource instanceof ReceivedResource);
  assert.equal(event.data.resource.totalBytes, 2n);
  const claim = event.data.resource.claim();
  assert.equal(claim.tag, 'Claimed');
  const bytes = [];
  for await (const value of claim.data) bytes.push(...value);
  assert.deepEqual(bytes, [1, 2]);
  assert.deepEqual([reader.closed, reader.destroyed], [1, 1]);
  assert.deepEqual(event.data.resource.claim(), { tag: 'AlreadyClaimed', data: { lane: 'Resource' } });
  client.release();
  assert.deepEqual([reader.closed, reader.destroyed], [1, 1]);
});

test('discarding a received resource frees it and later claims are closed', async () => {
  const { client, reader } = receiving([chunk(1)]);
  const { resource } = (await firstEvent(client)).data;
  resource.discard();
  resource.discard();
  assert.deepEqual([reader.closed, reader.destroyed, reader.chunks.length], [1, 1, 1]);
  assert.throws(() => resource.claim(), { name: 'PrnsExpoError', kind: 'ResourceClosed' });
  client.release();
  assert.equal(reader.closed, 1);
});

test('client release frees received resources that were never claimed', async () => {
  const { client, reader } = receiving([chunk(1)]);
  const { resource } = (await firstEvent(client)).data;
  client.release();
  assert.deepEqual([reader.closed, reader.destroyed], [1, 1]);
  assert.throws(() => resource.claim(), { name: 'PrnsExpoError', kind: 'ResourceClosed' });
});

test('the client does not keep dropped resources alive and release closes the live ones', async () => {
  const handle = new N.HostClientHandle();
  const dropped = new N.ResourceReader([chunk(1)]);
  const kept = new N.ResourceReader([chunk(2)]);
  handle.stream = new N.EventStream([resourceEvent(dropped), resourceEvent(kept)]);
  const client = borrowHost(handle);
  const events = client.applicationEvents();
  const reference = new WeakRef((await events.next()).value.data.resource);
  const { resource } = (await events.next()).value.data;
  assert.equal(await collected(reference), true);
  client.release();
  assert.deepEqual([dropped.closed, dropped.destroyed, kept.closed, kept.destroyed], [0, 0, 1, 1]);
  assert.throws(() => resource.claim(), { name: 'PrnsExpoError', kind: 'ResourceClosed' });
});

for (const [name, close] of [
  ['client release', ({ client }) => client.release()],
  ['discard', ({ resource }) => resource.discard()],
]) {
  test(`${name} during a claimed read fails the next read instead of ending it`, async () => {
    const { client, reader } = receiving([chunk(1), chunk(2)]);
    const { resource } = (await firstEvent(client)).data;
    const { data: read } = resource.claim();
    assert.deepEqual(await read.next(), { done: false, value: chunk(1) });
    close({ client, resource });
    await assert.rejects(read.next(), { name: 'PrnsExpoError', kind: 'ResourceClosed' });
    await assert.rejects(read.next(), { name: 'PrnsExpoError', kind: 'ResourceClosed' });
    assert.deepEqual([reader.closed, reader.destroyed, reader.chunks], [1, 1, [chunk(2)]]);
  });
}

test('stopping a session fails a claimed read that has not reached its end', async () => {
  const native = new N.HostSession(() => Promise.resolve());
  const reader = new N.ResourceReader([chunk(1), chunk(2)]);
  native.handle.stream = new N.EventStream([resourceEvent(reader)]);
  const session = new OwnedHostSession(native);
  const { resource } = (await firstEvent(session.host)).data;
  const { data: read } = resource.claim();
  await read.next();
  await session.stop();
  await assert.rejects(read.next(), { name: 'PrnsExpoError', kind: 'ResourceClosed' });
  assert.deepEqual([reader.closed, native.handle.destroyed, native.destroyed], [1, 1, 1]);
});

test('a lease that fails to close does not stop release from freeing the others', async () => {
  const native = new N.HostSession(() => Promise.resolve());
  const { handle } = native;
  const failure = new Error('close failed');
  handle.stream.closeStream = () => { throw failure; };
  const session = new OwnedHostSession(native);
  session.host.applicationEvents();
  session.host.beginResourceUpload('link', 1n);
  await assert.rejects(session.stop(), error => {
    assert.deepEqual([error.name, error.kind, error.cause], ['PrnsExpoError', 'ReleaseFailed', failure]);
    return true;
  });
  assert.deepEqual([handle.stream.destroyed, handle.upload.aborted, handle.upload.destroyed, handle.destroyed, native.destroyed],
    [1, 1, 1, 1, 1]);
  session.host.release();
  assert.equal(handle.destroyed, 1);
});

test('the diagnostic lane lifts diagnostics and rejects application events', async () => {
  const handle = new N.HostClientHandle();
  handle.diagnosticStream = new N.EventStream([
    { tag: N.HostEvent_Tags.Diagnostic, inner: { event: { tag: 'DiagnosticsDropped', data: { count: 2n } } } },
    { tag: N.HostEvent_Tags.Application, inner: { event: { tag: 'SingleDelivery' } } },
  ]);
  const diagnostics = borrowHost(handle).diagnostics();
  assert.deepEqual(await diagnostics.next(), { done: false, value: { lifted: { tag: 'DiagnosticsDropped', data: { count: 2n } } } });
  await assert.rejects(diagnostics.next(), { name: 'PrnsExpoError', kind: 'UnexpectedEvent' });
  assert.deepEqual([handle.diagnosticStream.closed, handle.diagnosticStream.destroyed], [1, 1]);
});

test('application lanes lift remote control events and reject diagnostics', async () => {
  const handle = new N.HostClientHandle();
  handle.stream = new N.EventStream([
    { tag: N.HostEvent_Tags.RemoteControl, inner: { event: 'remote' } },
    { tag: N.HostEvent_Tags.Diagnostic, inner: { event: 'diagnostic' } },
  ]);
  const events = borrowHost(handle).applicationEvents();
  assert.deepEqual(await events.next(), { done: false, value: { tag: 'RemoteControl', data: { lifted: 'remote' } } });
  await assert.rejects(events.next(), { name: 'PrnsExpoError', kind: 'UnexpectedEvent' });
  assert.equal(handle.stream.closed, 1);
});

test('a finished upload settles once and is no longer owned by the client', async () => {
  const handle = new N.HostClientHandle();
  const client = borrowHost(handle);
  const upload = client.beginResourceUpload('link', 1n);
  await upload.writeChunk(chunk(7));
  assert.deepEqual(await upload.finish(), { lifted: { tag: 'Delivered' } });
  assert.deepEqual([handle.upload.written, handle.upload.destroyed, handle.upload.aborted], [[chunk(7)], 1, 0]);
  await assert.rejects(upload.writeChunk(chunk(8)), { name: 'PrnsExpoError', kind: 'UploadClosed' });
  await assert.rejects(upload.finish(), { name: 'PrnsExpoError', kind: 'UploadClosed' });
  client.release();
  assert.deepEqual([handle.upload.destroyed, handle.upload.aborted], [1, 0]);
});

test('an aborted upload is freed once and released clients refuse new work', () => {
  const handle = new N.HostClientHandle();
  const client = borrowHost(handle);
  client.beginResourceUpload('link', 1n).abort();
  client.release();
  assert.deepEqual([handle.upload.aborted, handle.upload.destroyed], [1, 1]);
  assert.throws(() => client.beginResourceUpload('link', 1n), { name: 'PrnsExpoError', kind: 'ClientReleased' });
});

test('wrappers reject objects that are not generated native handles', () => {
  assert.throws(() => borrowHost({}), { name: 'PrnsExpoError', kind: 'UnexpectedNativeObject' });
});
