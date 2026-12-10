// Load the TypeScript sources with generated modules replaced by test doubles.
import { registerHooks } from 'node:module';

const sources = new URL('../../src/', import.meta.url).href;
const moduleSource = source => `data:text/javascript,${encodeURIComponent(source)}`;
const fixture = name => new URL(name, import.meta.url).href;
const state = 'globalThis.prnsBindingsFixture';
const replacements = new Map([
  ['personal-rns/contract', moduleSource('export {};')],
  ['personal-rns/remote-control', moduleSource('export const REMOTE_CONTROL_SEMANTIC_FINGERPRINT = "remote-control";')],
  ['./bindings.native', fixture('./session-bindings.mjs')],
  ['./generated/remote-control-adapter.generated', moduleSource(
    'export const bindRemoteControlOperations = () => ({}); export const liftRemoteControlHostRemoteControlEvent = value => ({ lifted: value });')],
  ['./generated/host-adapter.generated', fixture('./host-adapter.mjs')],
  ['./platform.native', moduleSource('export const defaultStoragePath = () => Promise.resolve("/storage");')],
  ['@ubjs/react-native', moduleSource('export {};')],
  ['expo-modules-core', moduleSource(`export const requireNativeModule = () => ${state}.platform;`)],
  ['./generated/prns_host_uniffi', moduleSource(
    `export default { initialize() { ${state}.initialized++; } }; export const bindingContract = () => ${state}.contract;`)],
  ['./generated/prns_host_uniffi-ffi', moduleSource(`export default () => ${state}.ffi;`)],
  ['./generated/native-image.generated', moduleSource('export const NATIVE_IMAGE = "prns_host_mobile";')],
  ['./generated/contract.generated', moduleSource('export const HOST_SEMANTIC_FINGERPRINT = "host";')],
]);

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (context.parentURL?.startsWith(sources)) {
      const replacement = replacements.get(specifier);
      if (replacement !== undefined) return { url: replacement, shortCircuit: true };
      if (specifier.startsWith('./')) return { url: new URL(`${specifier}.ts`, context.parentURL).href, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});

export const source = name => new URL(name, sources).href;
export const wrapper = await import(source('index.native.ts'));
