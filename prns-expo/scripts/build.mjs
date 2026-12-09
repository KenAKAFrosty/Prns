#!/usr/bin/env node
// Compile an SDK package's src/ to dist/ with the host contract adapters that prns-host owns.
import { execFileSync } from 'node:child_process';
import { cpSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const { values } = parseArgs({ options: { package: { type: 'string' } } });
const target = resolve(values.package ?? root);
// Staging stays inside this package so a disposable aggregate destination
// resolves the same compiler and type dependencies as the SDK itself.
const build = resolve(root, 'build');
const adapters = resolve(root, '../prns-host/bindings/uniffi/typescript');

rmSync(build, { recursive: true, force: true });
rmSync(resolve(target, 'dist'), { recursive: true, force: true });
cpSync(resolve(target, 'src'), resolve(build, 'src'), { recursive: true });
for (const name of ['host-adapter.generated.ts', 'remote-control-adapter.generated.ts']) {
  cpSync(resolve(adapters, name), resolve(build, 'src/generated', name));
}
writeFileSync(resolve(build, 'tsconfig.json'), JSON.stringify({
  extends: resolve(root, 'tsconfig.build.json'),
  compilerOptions: { rootDir: 'src', outDir: resolve(target, 'dist') },
  include: ['src/**/*.ts'],
}));
const tsc = createRequire(resolve(root, 'package.json')).resolve('typescript/bin/tsc');
try {
  execFileSync(process.execPath, [tsc, '-p', resolve(build, 'tsconfig.json')], { stdio: 'inherit' });
} finally {
  rmSync(build, { recursive: true, force: true });
}
