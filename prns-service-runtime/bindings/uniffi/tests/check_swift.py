#!/usr/bin/env python3
"""Build the service runtime image, generate Swift, and run a Swift consumer.

The default run selects the archive, text and contact-card features. With
--connections it also selects saved connections and runs the connections
fixture, which shares the host's connections journey.
"""
import argparse
import json
from pathlib import Path
import platform
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[4]
BINDINGS = Path(__file__).resolve().parents[1]
IMAGE = BINDINGS / 'image'
IMAGE_PACKAGE = 'prns-service-runtime-uniffi-image'
IMAGE_LIBRARY = 'prns_service_runtime_image'
CONSUMER_MODULE = 'PrnsServiceRuntimeImage'
FEATURES = ('archive', 'text', 'contact-card')
CONSUMER_TIMEOUT_SECONDS = 120
sys.path.insert(0, str(ROOT / 'tools/uniffi'))
import tooling

PREFIX = 'uniffi_prns_service_runtime_uniffi_fn_'
EXPORTS = (
    'constructor_servicenetworkstart_new',
    'constructor_serviceruntime_open',
    'method_serviceruntime_ready',
    'method_serviceruntime_status',
    'method_serviceruntime_identities',
    'method_serviceruntime_groups',
    'method_serviceruntime_announcements',
    'method_serviceruntime_start_networking',
    'method_serviceruntime_stop_networking',
    'method_serviceruntime_network_ready',
    'method_serviceruntime_host',
    'method_serviceruntime_shutdown',
    'method_serviceruntimeclose_wait',
    'method_serviceruntimenetworkchange_generation',
    'method_serviceruntimenetworkchange_wait',
    'func_group_service',
)
CONNECTION_EXPORTS = ('method_serviceruntime_connection_binding',)
# Each client keeps its own namespace; the runtime bindings only hand it out.
CLIENT_METHODS = (
    'uniffi_prns_identities_fn_method_identitycatalogclient_create_or_recover',
    'uniffi_prns_groups_fn_method_client_execute',
    'uniffi_prns_host_uniffi_fn_method_hostclienthandle_snapshot',
)
# Packages that must never be in the image, whatever its features.
FORBIDDEN = {'prns-lxmf', 'prns-lxmf-wire', 'prns-react-native', 'uniffi_bindgen_react_native'}


def check_inventory(headers, connections):
    expected = {PREFIX + name for name in EXPORTS + (CONNECTION_EXPORTS if connections else ())}
    actual = set(re.findall(rf'\b({PREFIX}(?:constructor|method|func)_\w+)\s*\(', headers))
    if actual != expected:
        raise ValueError(f'runtime exports changed: missing={sorted(expected - actual)}, extra={sorted(actual - expected)}')
    missing = [name for name in CLIENT_METHODS if name not in headers]
    if missing:
        raise ValueError(f'client namespaces missing from the image: {missing}')


def check_dependencies(env, features):
    """Check the image's graph for the host platform, without the generator."""
    target = 'aarch64-apple-darwin' if platform.machine() == 'arm64' else 'x86_64-apple-darwin'
    command = ['cargo', 'metadata', '--locked', '--format-version', '1',
               '--manifest-path', IMAGE / 'Cargo.toml', '--filter-platform', target]
    if features:
        command.extend(['--features', ','.join(features)])
    metadata = json.loads(tooling.capture(*command, env=env))
    packages = {package['id']: package for package in metadata['packages']}
    nodes = {node['id']: node for node in metadata['resolve']['nodes']}
    pending = [key for key, package in packages.items() if package['name'] == IMAGE_PACKAGE]
    selected = set()
    while pending:
        package = pending.pop()
        if package not in selected:
            selected.add(package)
            pending.extend(dependency['pkg'] for dependency in nodes[package]['deps']
                           if any(kind['kind'] != 'dev' for kind in dependency['dep_kinds']))
    names = {packages[package]['name'] for package in selected}
    if names & FORBIDDEN:
        raise ValueError(f'the image depends on {sorted(names & FORBIDDEN)}')
    if any('applications' in Path(packages[package]['manifest_path']).parts for package in selected):
        raise ValueError('the image depends on application code')
    selections = {
        'prns-host-runtime': ('connections', 'connections'),
        'prns-groups': ('text', 'text'),
        'prns-service-runtime': ('archive', 'archive'),
    }
    for package in selected:
        selection = selections.get(packages[package]['name'])
        if selection is not None:
            feature, requested = selection
            if (feature in nodes[package]['features']) != (requested in features):
                raise ValueError(f'{packages[package]["name"]} {feature} differs from the requested features')
    if ('prns-contact-card' in names) != ('contact-card' in features):
        raise ValueError('the contact-card codec differs from the requested features')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--connections', action='store_true', help='also select saved connections')
    args = parser.parse_args()
    if sys.platform != 'darwin':
        raise SystemExit('the Swift consumer needs macOS and the Xcode command-line tools')
    env = tooling.environment(ROOT / 'target')
    target = Path(env['CARGO_TARGET_DIR'])
    if not target.is_absolute():
        target = ROOT / target
    env['CARGO_TARGET_DIR'] = str(target)
    target.mkdir(parents=True, exist_ok=True)
    features = FEATURES + (('connections',) if args.connections else ())
    check_dependencies(env, ())
    check_dependencies(env, features)
    with tempfile.TemporaryDirectory(prefix='service-runtime-swift-', dir=target) as temporary:
        output = Path(temporary)
        recipe = tooling.BindingRecipe(
            manifest=IMAGE / 'Cargo.toml', package=IMAGE_PACKAGE, library_name=IMAGE_LIBRARY,
            outputs={tooling.Language.SWIFT: output}, features=('uniffi-bindgen', *features),
        )
        for path, content in tooling.generated_files(recipe, env).items():
            path.write_text(content)
        check_inventory('\n'.join(path.read_text() for path in output.glob('*.h')), args.connections)
        generated = sorted(output.glob('*.swift'))
        sources = [BINDINGS / 'tests/swift_support.swift']
        if args.connections:
            sources += [ROOT / 'prns-host/bindings/uniffi/tests/connections_journey.swift',
                        BINDINGS / 'tests/connections_conformance.swift']
        else:
            sources.append(BINDINGS / 'tests/swift_conformance.swift')
        fixture = output / 'consumer.swift'
        fixture.write_text(''.join(source.read_text() for source in sources))
        executable = tooling.compile_swift_consumer(
            generated_sources=generated,
            module_maps=sorted(output.glob('*.modulemap')), module_name=CONSUMER_MODULE,
            native_library=target / f'debug/lib{IMAGE_LIBRARY}.dylib',
            fixture=fixture, output_dir=output, env=env,
        )
        subprocess.run([str(executable)], env=env, check=True, timeout=CONSUMER_TIMEOUT_SECONDS)


if __name__ == '__main__':
    main()
