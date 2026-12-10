#!/usr/bin/env python3
"""Generate the general Expo SDK from exactly one selected native image."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

PACKAGE = Path(__file__).resolve().parents[1]
ROOT = PACKAGE.parent
sys.path.insert(0, str(PACKAGE / 'tools'))
sys.path.insert(0, str(ROOT / 'tools/uniffi'))
import outputs
import package_staging
import react_native
import tooling


def image_provider(path):
    provider = json.loads(path.read_text())
    if provider.get('schemaVersion') != 1:
        raise ValueError('unsupported native image provider version')
    unknown = set(provider) - {'schemaVersion', 'id', 'package', 'libraryName', 'crateDirectory',
                               'features', 'generationFeatures'}
    if unknown:
        raise ValueError(f'unknown image provider fields: {sorted(unknown)}')
    for key in ('id', 'package', 'libraryName'):
        if not isinstance(provider.get(key), str) or not re.fullmatch(r'[a-z][a-z0-9_-]*', provider[key]):
            raise ValueError(f'invalid image provider {key}')
    if not re.fullmatch(r'[a-z][a-z0-9_]*', provider['libraryName']):
        raise ValueError('image libraryName must be a Rust library identifier')
    for key in ('features', 'generationFeatures'):
        if not isinstance(provider.get(key, []), list) or not all(isinstance(value, str) for value in provider.get(key, [])):
            raise ValueError(f'image {key} must be a list of strings')
    if not isinstance(provider.get('crateDirectory'), str):
        raise ValueError('image provider crateDirectory must be a path')
    provider['crateDirectory'] = (path.parent / provider['crateDirectory']).resolve()
    provider['manifest'] = provider['crateDirectory'] / 'Cargo.toml'
    if not provider['manifest'].is_file():
        raise ValueError(f"image provider crate has no Cargo.toml: {provider['crateDirectory']}")
    return provider


def selection_files(provider, destination=PACKAGE):
    image = provider['libraryName']
    selection = {'schemaVersion': 1, 'provider': provider['id'], 'libraryName': image}
    return {
        destination / 'native-image.json': json.dumps(selection, indent=2) + '\n',
        destination / 'src/generated/native-image.generated.ts': f'// Generated image selection.\nexport const NATIVE_IMAGE = {json.dumps(image)};\n',
        destination / 'ios/NativeImage.generated.swift': f'// Generated image selection.\nenum PrnsNativeImage {{ static let name = {json.dumps(image)} }}\n',
        destination / 'android/src/main/java/rs/reticulum/prns/expo/NativeImage.generated.kt': f'// Generated image selection.\npackage rs.reticulum.prns.expo\ninternal object PrnsNativeImage {{ const val name = {json.dumps(image)} }}\n',
    }


def selected_destination(provider, destination):
    destination = package_staging.destination_path(PACKAGE, destination)
    default = json.loads((PACKAGE / 'providers/default.json').read_text())
    if destination == PACKAGE and any(provider[key] != default[key] for key in ('id', 'libraryName')):
        raise ValueError('an aggregate provider requires a separate --destination')
    selection = destination / 'native-image.json'
    if destination != PACKAGE and selection.exists():
        existing = json.loads(selection.read_text())
        if existing['libraryName'] != provider['libraryName']:
            raise ValueError('SDK destination already selects another image; choose a clean destination')
    return destination


def android_bluetooth_files(destination):
    """Package exact generic sources without adding a sibling checkout dependency."""
    files = {}
    for area in ('main', 'test'):
        source = ROOT / 'prns-host/platform/android/bluetooth/src' / area / 'java'
        paths = sorted(source.rglob('*.kt'))
        if not paths:
            raise ValueError(f'shared Android Bluetooth {area} sources are missing')
        for path in paths:
            if path.is_symlink():
                raise ValueError(f'symlink in shared Android Bluetooth sources: {path}')
            files[destination / 'android/src' / area / 'java' / path.relative_to(source)] = path.read_text()
    return files


def write_native_bindings(files, destination):
    """Replace the Kotlin and Swift bindings with those of the image being built."""
    for relative in package_staging.NATIVE_BINDINGS:
        path = destination
        for part in relative.parts:
            path = path / part
            if path.is_symlink():
                raise ValueError(f'symlink in native binding output: {relative}')
        shutil.rmtree(destination / relative, ignore_errors=True)
    for path, content in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)


def generate(provider, cli, env, check, destination=PACKAGE, native=False):
    destination = selected_destination(provider, destination)
    outputs.existing_outputs(*outputs.ownership(destination, PACKAGE / 'outputs.json'))
    # The selected image determines the name for JSI and JNA alike. Canonical
    # namespace and semantic conversions are independent of the image provider.
    swift, kotlin = (destination / relative for relative in package_staging.NATIVE_BINDINGS)
    recipe = tooling.BindingRecipe(
        manifest=provider['manifest'], package=provider['package'],
        library_name=provider['libraryName'],
        outputs={tooling.Language.SWIFT: swift, tooling.Language.KOTLIN: kotlin} if native else {},
        features=tuple([*provider.get('features', []), *provider.get('generationFeatures', [])]),
    )
    files = react_native.typescript_files(cli, recipe, destination / 'src/generated', env)
    native_files = tooling.generated_files(recipe, env) if native else {}
    # Native namespaces from one selected image compile together: cross-namespace
    # Swift types share this module, and Kotlin imports keep their owning packages.
    # Only TypeScript is split: compositions own their domain modules and import
    # the SDK's single canonical host converter rather than duplicating it.
    sdk_typescript = {'prns_host_uniffi.ts', 'prns_host_uniffi-ffi.ts'}
    files = {path: content for path, content in files.items() if path.name in sdk_typescript}
    transport = (ROOT / 'prns-host/bindings/uniffi/src/transport.generated.rs').read_text()
    fingerprint = re.search(r'HOST_SEMANTIC_FINGERPRINT: &str =\s*"([0-9a-f]+)"', transport)
    if fingerprint is None:
        raise ValueError('generated host transport lacks its semantic fingerprint')
    files[destination / 'src/generated/contract.generated.ts'] = (
        '// Generated canonical host fingerprint.\n'
        f'export const HOST_SEMANTIC_FINGERPRINT = {json.dumps(fingerprint.group(1))};\n')
    files.update(selection_files(provider, destination))
    files.update(android_bluetooth_files(destination))
    for name in ('LICENSE-MIT', 'LICENSE-APACHE'):
        files[destination / name] = (ROOT / name).read_text()
    package_staging.synchronize(PACKAGE, destination, check)
    outputs.synchronize_outputs(files, check, destination, PACKAGE / 'outputs.json')
    if native:
        write_native_bindings(native_files, destination)


def build(provider, cli, env, args, destination=PACKAGE):
    destination = selected_destination(provider, destination)
    # Keep the temporary configuration beside package.json so ubrn writes the
    # selected framework/jniLibs into this package, irrespective of Rust location.
    text = f'''rust:
  directory: {json.dumps(str(provider['crateDirectory']))}
  manifestPath: {json.dumps(str(provider['crateDirectory'] / 'Cargo.toml'))}
bindings:
  ts: src/generated
jsi2:
  ts: src/generated
  androidTargets: [arm64-v8a, x86_64]
  minIosVersion: "17.0"
  bundleIdPrefix: rs.reticulum.prns.host
ios:
  targets: [aarch64-apple-ios, aarch64-apple-ios-sim]
  cargoExtras: {json.dumps(['--locked', '--lib', *(['--features', ','.join(provider['features'])] if provider.get('features') else [])])}
android:
  apiLevel: 29
  cargoExtras: {json.dumps(['--locked', '--lib', *(['--features', ','.join(provider['features'])] if provider.get('features') else [])])}
'''
    with tempfile.NamedTemporaryFile(mode='w', suffix='.yaml', prefix='.ubrn-', dir=destination) as config:
        config.write(text)
        config.flush()
        react_native.build_mobile(cli, env, args, Path(config.name))


def main():
    selection = argparse.ArgumentParser(add_help=False)
    selection.add_argument('--provider', type=Path, default=PACKAGE / 'providers/default.json')
    selection.add_argument('--destination', type=Path, default=PACKAGE,
                           help='disposable package destination; required for aggregate providers')
    selection.add_argument('--cache-dir', type=Path, default=Path(os.environ.get('PRNS_UBRN_CACHE', ROOT / 'target/ubrn-tooling')))
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    gen = commands.add_parser('generate', parents=[selection])
    gen.add_argument('--check', action='store_true')
    for name in ('ios', 'android'):
        native = commands.add_parser(name, parents=[selection])
        native.add_argument('--release', action='store_true')
        native.add_argument('--targets')
        if name == 'ios':
            native.add_argument('--sim-only', action='store_true')
    args = parser.parse_args()
    try:
        provider = image_provider(args.provider.resolve())
        args.destination = selected_destination(provider, args.destination)
        env = tooling.environment(ROOT / 'target/prns-expo')
        cache = args.cache_dir.expanduser().resolve()
        cache.mkdir(parents=True, exist_ok=True)
        cli = react_native.generator(cache, env)
        native = args.command != 'generate'
        generate(provider, cli, env, not native and args.check, args.destination, native)
        if args.command != 'generate':
            build(provider, cli, env, args, args.destination)
    except (ValueError, KeyError, FileNotFoundError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'PRNS Expo bindings: {error}\n')


if __name__ == '__main__':
    main()
