"""Check which npm packages the production Android and iOS bundles ship.

CI exports the production Metro bundle for each platform, attributes every
bundled module and asset to its owning package in the locked production
closure, and compares the resulting `name@version` set with the committed
allowlist in `release/licenses/app-npm/shipped-packages.json`. The in-app npm
notices are generated from that allowlist, so an app or SDK source edit changes
nothing committed unless it ships a package that is not already listed.

    npm_inventory.py --check           export both platforms and compare
    npm_inventory.py --write           export both platforms and rewrite the allowlist
    npm_inventory.py --verify-map P M  check a release build's source map against the allowlist
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import npm_closure  # noqa: E402

ROOT = npm_closure.ROOT
ALLOWLIST = Path('release/licenses/app-npm/shipped-packages.json')
PLATFORMS = ('android', 'ios')
APP = 'applications/prns/app'
# Sources that are part of this repository rather than an npm archive.
FIRST_PARTY = (
    'applications/prns/app/',
    'applications/prns/bindings/',
    'applications/prns/platform/',
    'applications/target/expo-sdk/',
    'prns-expo/',
    'prns-js/',
)
EMBEDDED_THIRD_PARTY = re.compile(r'(^|/)(vendor|vendored|third[_-]party)(/|$)', re.I)
HERMES_MAGIC = bytes.fromhex('c61fbc03c103191f')


def npm_root(path: str) -> str | None:
    """`applications/node_modules/@scope/name/lib/x.js` -> `applications/node_modules/@scope/name`."""
    prefix, separator, leaf = path.rpartition('/node_modules/')
    if not separator:
        return None
    parts = leaf.split('/')
    count = 2 if parts[0].startswith('@') else 1
    if len(parts) <= count:
        raise ValueError(f'missing npm file path: {path}')
    return prefix + separator + '/'.join(parts[:count])


def virtual(source: str) -> bool:
    """Metro's generated modules: polyfills, the prelude and route contexts."""
    return '\0' in source or PurePosixPath(source).name == '__prelude__' or '?ctx=' in source


def normalize(root: Path, source: str, source_root: str = '') -> str | None:
    """Return a repository-relative path for a source map entry, or None if virtual."""
    if not isinstance(source, str) or not source:
        raise ValueError(f'invalid bundle source: {source!r}')
    raw = posixpath.join(source_root, source) if source_root and not source.startswith('/') else source
    if virtual(raw):
        return None
    if raw.startswith(str(root) + '/'):
        relative = raw[len(str(root)) + 1:]
    elif raw.startswith('/'):
        # Metro names sources relative to its server root, the applications
        # workspace. A file outside that root, such as the linked `prns-js`, is
        # named without its leading `..`, so it is found from the repository root.
        inside = posixpath.normpath('applications' + raw)
        outside = posixpath.normpath(raw.lstrip('/'))
        relative = outside if not (root / inside).exists() and (root / outside).exists() else inside
    else:
        candidates = [posixpath.normpath(posixpath.join(base, raw)) for base in ('applications', APP, '.')]
        relative = next((path for path in candidates if (root / path).exists()), candidates[0])
    if relative.startswith('../') or relative == '..' or relative.startswith('/'):
        raise ValueError(f'bundle source escapes the repository: {source!r}')
    return relative


def owners(closure: dict) -> dict[str, dict]:
    return {location: package for package in closure['packages'] for location in package['locations']}


def classify(paths, closure: dict) -> tuple[set[str], set[str]]:
    """Split bundled paths into shipped `name@version` identities and first-party files."""
    located = owners(closure)
    identities, first_party = set(), set()
    for path in sorted(paths):
        root = npm_root(path)
        if root is not None:
            project, _, rest = root.partition('/')
            package = located.get(f'{project}/{rest}')
            if package is None:
                raise ValueError(f'bundled module is outside the locked production closure: {root}')
            identities.add(npm_closure.identity(package))
        elif path.startswith(FIRST_PARTY):
            if EMBEDDED_THIRD_PARTY.search(path):
                raise ValueError(f'first-party bundle source contains embedded third-party code: {path}')
            first_party.add(path)
        else:
            raise ValueError(f'unclassified bundle source: {path}')
    return identities, first_party


def map_sources(data: dict, depth: int = 0):
    """Yield (source, sourceRoot) from a plain or indexed version 3 source map."""
    if not isinstance(data, dict) or data.get('version') != 3 or depth > 8:
        raise ValueError('invalid Metro source map')
    if 'sections' in data:
        for section in data['sections']:
            if 'url' in section or not isinstance(section.get('map'), dict):
                raise ValueError('expected a self-contained indexed Metro source map')
            yield from map_sources(section['map'], depth + 1)
        return
    sources = data.get('sources')
    if not isinstance(sources, list):
        raise ValueError('invalid Metro source list')
    for source in sources:
        yield source, data.get('sourceRoot') or ''


def map_paths(root: Path, source_map: dict) -> set[str]:
    return {path for source, source_root in map_sources(source_map)
            if (path := normalize(root, source, source_root)) is not None}


def export_paths(root: Path, platform: str, out: Path) -> set[str]:
    """Bundled module and asset paths from one `expo export` output directory."""
    metadata = json.loads((out / 'metadata.json').read_text())['fileMetadata'][platform]
    bundle = metadata['bundle']
    if not bundle.startswith(f'_expo/static/js/{platform}/') or not bundle.endswith('.hbc'):
        raise ValueError(f'expected a {platform} Hermes bundle, found {bundle!r}')
    if (out / bundle).read_bytes()[:8] != HERMES_MAGIC:
        raise ValueError(f'invalid {platform} Hermes bytecode')
    paths = map_paths(root, json.loads((out / (bundle + '.map')).read_text()))
    assetmap = out / 'assetmap.json'
    if assetmap.is_file():
        for info in json.loads(assetmap.read_text()).values():
            for filename in info.get('files', []):
                path = normalize(root, filename)
                if path is not None:
                    paths.add(path)
    return paths


def export(root: Path, platform: str, out: Path) -> None:
    env = dict(os.environ, CI='1', NODE_ENV='production', EXPO_OFFLINE='1', EXPO_NO_TELEMETRY='1',
               EXPO_NO_DOTENV='1', PRNS_APP_VARIANT='production')
    expo = root / 'applications/node_modules/.bin/expo'
    subprocess.run([str(expo), 'export', '--platform', platform, '--source-maps', 'external',
                    '--dump-assetmap', '--max-workers', '2', '--output-dir', str(out)],
                   cwd=root / APP, env=env, check=True)


def inventory(root: Path = ROOT) -> dict[str, list[str]]:
    closure = npm_closure.app_closure(root)
    result = {}
    with tempfile.TemporaryDirectory(prefix='prns-app-inventory-') as temporary:
        for platform in PLATFORMS:
            out = Path(temporary) / platform
            export(root, platform, out)
            identities, first_party = classify(export_paths(root, platform, out), closure)
            if not any(path.startswith(APP + '/src/') for path in first_party):
                raise ValueError(f'{platform} export does not contain the application implementation')
            result[platform] = sorted(identities)
    return result


def read_allowlist(root: Path = ROOT) -> dict[str, list[str]]:
    document = json.loads((root / ALLOWLIST).read_text())
    if document.get('schema') != 1 or set(document.get('platforms', {})) != set(PLATFORMS):
        raise ValueError(f'{ALLOWLIST}: unsupported allowlist shape')
    for platform, entries in document['platforms'].items():
        if entries != sorted(set(entries)) or not all(re.fullmatch(r'(@[^/@]+/)?[^/@]+@[^@\s]+', e) for e in entries):
            raise ValueError(f'{ALLOWLIST}: {platform} entries must be sorted unique name@version strings')
    return document['platforms']


def allowlist_document(platforms: dict[str, list[str]]) -> str:
    return json.dumps({
        'schema': 1,
        'description': 'npm packages whose code or assets ship in the production PRNS Chat bundle, by platform. '
                       'CI compares the exported bundles against this list; the in-app npm notices are '
                       'generated from it. Regenerate with ./tools/prns run repo.app.inventory -- --write.',
        'platforms': {platform: sorted(platforms[platform]) for platform in PLATFORMS},
    }, indent=2) + '\n'


def compare(allowed: dict[str, list[str]], shipped: dict[str, list[str]]) -> tuple[list[str], list[str]]:
    """Return (unlisted, unused). Unlisted packages fail; unused entries only warn."""
    unlisted, unused = [], []
    for platform in PLATFORMS:
        expected, actual = set(allowed.get(platform, ())), set(shipped.get(platform, ()))
        unlisted += [f'{platform}: {entry}' for entry in sorted(actual - expected)]
        unused += [f'{platform}: {entry}' for entry in sorted(expected - actual)]
    return unlisted, unused


def verify_map(root: Path, platform: str, source_map: Path) -> dict:
    """Check that a release build ships only allowlisted npm packages."""
    if platform not in PLATFORMS:
        raise ValueError(f'unknown release platform: {platform}')
    identities, first_party = classify(map_paths(root, json.loads(source_map.read_text())),
                                       npm_closure.app_closure(root))
    unlisted, _ = compare(read_allowlist(root), {platform: sorted(identities)})
    if unlisted:
        raise ValueError('release bundle ships npm packages missing from the allowlist:\n' + '\n'.join(unlisted))
    return {'platform': platform, 'packages': len(identities), 'first_party_sources': len(first_party)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--check', action='store_true')
    mode.add_argument('--write', action='store_true')
    mode.add_argument('--verify-map', nargs=2, metavar=('PLATFORM', 'MAP'))
    args = parser.parse_args()
    if args.verify_map:
        platform, source_map = args.verify_map
        print(json.dumps(verify_map(ROOT, platform, Path(source_map)), indent=2))
        return 0
    shipped = inventory(ROOT)
    if args.write:
        (ROOT / ALLOWLIST).write_text(allowlist_document(shipped))
        print(f'Wrote {ALLOWLIST}; regenerate the notices with ./tools/prns run repo.app.licenses.generate')
        return 0
    unlisted, unused = compare(read_allowlist(ROOT), shipped)
    for entry in unused:
        print(f'note: allowlisted but not shipped: {entry}', file=sys.stderr)
    if unlisted:
        print('The production bundle ships npm packages missing from the allowlist:', *unlisted,
              'Review their licenses, then run ./tools/prns run repo.app.licenses.generate -- --inventory.',
              sep='\n', file=sys.stderr)
        return 1
    print(f"Production bundles ship only allowlisted npm packages "
          f"({', '.join(f'{p}: {len(shipped[p])}' for p in PLATFORMS)}).")
    return 0


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        raise SystemExit(f'App npm inventory: {error}')
