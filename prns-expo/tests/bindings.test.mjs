import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { source } from './fixtures/wrapper.mjs';

const compatible = () => ({
  platform: { nativeImage: 'prns_host_mobile' },
  ffi: { $uniffiBlessPointer() {} },
  contract: { semanticFingerprint: 'host', remoteControlFingerprint: 'remote-control' },
  initialized: 0,
});
let instance = 0;

async function load(change) {
  const fixture = compatible();
  change(fixture);
  globalThis.prnsBindingsFixture = fixture;
  try {
    await import(`${source('bindings.native.ts')}?instance=${++instance}`);
    return { loaded: true, initialized: fixture.initialized };
  } catch (error) {
    return { loaded: false, initialized: fixture.initialized, name: error.name, kind: error.kind };
  }
}

test('bindings load when the native image, runtime patch and contracts match', async () => {
  assert.deepEqual(await load(() => {}), { loaded: true, initialized: 1 });
});

for (const [kind, initialized, change] of [
  ['NativeImageMismatch', 0, fixture => { fixture.platform.nativeImage = 'another_image'; }],
  ['RuntimeUnpatched', 1, fixture => { delete fixture.ffi.$uniffiBlessPointer; }],
  ['HostContractMismatch', 1, fixture => { fixture.contract.semanticFingerprint = 'stale'; }],
  ['RemoteControlContractMismatch', 1, fixture => { fixture.contract.remoteControlFingerprint = 'stale'; }],
]) {
  test(`bindings refuse to load with ${kind}`, async () => {
    assert.deepEqual(await load(change), { loaded: false, initialized, name: 'PrnsExpoError', kind });
  });
}

test('every native entry point loads the bindings through the checked loader', () => {
  const { exports } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
  const native = Object.entries(exports).flatMap(([path, entry]) => entry['react-native'] ? [[path, entry['react-native']]] : []);
  assert.deepEqual(native, [['.', './dist/index.native.js'], ['./bindings', './dist/bindings.native.js']]);
  assert.match(readFileSync(new URL('../src/index.native.ts', import.meta.url), 'utf8'), /^import \* as N from "\.\/bindings\.native";$/m);
});
