"""The app's locked production npm closure, including source-linked packages.

The lock's `dev` bit is not a reachability proof: workspace peers may be marked
as development dependencies at the installer root. Start from the application
and follow runtime and peer edges instead. The staged SDK is represented by its
owning source manifest, never by ignored output or installed node_modules.
"""
from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / 'validation/security'))
from npm_lockfile import has_registry_integrity, reviewed_mobile_runtime_license  # noqa: E402

# Lock paths of the application's source packages and the manifests that own them.
SOURCE_MANIFESTS = {
    'prns/app': 'applications/prns/app/package.json',
    'prns/bindings': 'applications/prns/bindings/package.json',
    'prns/platform': 'applications/prns/platform/package.json',
    'target/expo-sdk': 'prns-expo/package.json',
}
LINKED_PROJECTS = {'../prns-js': 'prns-js'}
DEPENDENCY_FIELDS = ('dependencies', 'optionalDependencies', 'peerDependencies', 'peerDependenciesMeta')
MAX_ARCHIVE_BYTES = 100 * 1024 * 1024
MAX_NOTICE_BYTES = 4 * 1024 * 1024
NOTICE_PREFIXES = ('LICENSE', 'LICENCE', 'NOTICE', 'COPYING', 'COPYRIGHT', 'UNLICENSE')


def _name(path: str, metadata: dict) -> str:
    return metadata.get('name') or path.rsplit('node_modules/', 1)[-1]


def read_locks(root: Path) -> dict[str, dict]:
    locks = {}
    for project in ('applications', *LINKED_PROJECTS.values()):
        lock = json.loads((root / project / 'package-lock.json').read_text())
        if lock.get('lockfileVersion') != 3 or not isinstance(lock.get('packages'), dict):
            raise ValueError(f'{project}: expected npm lockfile v3 package map')
        locks[project] = lock['packages']
    return locks


def app_closure(root: Path = ROOT) -> dict:
    locks = read_locks(root)
    for project in locks:
        manifest = json.loads((root / project / 'package.json').read_text())
        for field in (*DEPENDENCY_FIELDS, 'devDependencies', 'workspaces'):
            if manifest.get(field, {}) != locks[project][''].get(field, {}):
                raise ValueError(f'{project}: package.json and locked {field} disagree')
    for path, source in SOURCE_MANIFESTS.items():
        actual = json.loads((root / source).read_text())
        locked = locks['applications'].get(path)
        if not isinstance(locked, dict):
            raise ValueError(f'app lock lacks source package {path}')
        for field in ('name', *DEPENDENCY_FIELDS):
            if actual.get(field, {}) != locked.get(field, {}):
                raise ValueError(f'{source}: staged/locked {field} disagrees with owning manifest')

    def resolve(project: str, requester: str, name: str) -> str | None:
        parent = PurePosixPath(requester)
        while True:
            path = str(parent / 'node_modules' / name)
            if path in locks[project]:
                return path
            if str(parent) == '.':
                return None
            parent = parent.parent

    pending = [('applications', 'prns/app')]
    visited = set()
    packages = {}
    omitted = set()
    optional_peers = []
    missing_peers = set()
    while pending:
        project, path = pending.pop()
        if (project, path) in visited:
            continue
        visited.add((project, path))
        metadata = locks[project][path]
        if metadata.get('link'):
            target = metadata.get('resolved')
            if project == 'applications' and target in LINKED_PROJECTS:
                pending.append((LINKED_PROJECTS[target], ''))
            elif project == 'applications' and target in SOURCE_MANIFESTS:
                pending.append((project, target))
            else:
                raise ValueError(f'{project}/{path}: unreviewed source link {target!r}')
            continue
        source = (project in LINKED_PROJECTS.values() and path == ''
                  or project == 'applications' and path in SOURCE_MANIFESTS)
        if not source:
            name = _name(path, metadata)
            if not metadata.get('version'):
                raise ValueError(f'{project}/{path}: reachable package has no locked version')
            record = {field: metadata.get(field) for field in ('version', 'license', 'resolved', 'integrity')}
            record.update(name=name, locations=[f'{project}/{path}'])
            if not has_registry_integrity(metadata):
                raise ValueError(f'{project}/{path}: package lacks exact registry source/integrity')
            identity = (name, record['version'], record['resolved'], record['integrity'])
            if identity in packages:
                if packages[identity]['license'] != record['license']:
                    raise ValueError(f'{name}: inconsistent license for the same locked archive')
                packages[identity]['locations'].extend(record['locations'])
            else:
                packages[identity] = record
        required = metadata.get('dependencies', {})
        optional = metadata.get('optionalDependencies', {})
        peers = metadata.get('peerDependencies', {})
        peer_meta = metadata.get('peerDependenciesMeta', {})
        for name in sorted(set(required) | set(optional) | set(peers)):
            target = resolve(project, path, name)
            # Source-linked library development locks install optional frameworks
            # that the app has not selected. Registry packages are different:
            # installed optional peers can auto-enable behavior at runtime.
            optional_peer = (name not in required and name not in optional
                             and peer_meta.get(name, {}).get('optional') is True)
            absent = target is None or locks[project][target] == {'optional': True}
            if optional_peer and (source or absent):
                optional_peers.append((project, path, name, target))
                continue
            if absent:
                if name not in optional:
                    # A package may bundle a capability whose peer is not installed.
                    # Keep that unsatisfied declaration for the audit; it supplies
                    # no archive bytes to collect into notices.
                    if name in peers and name not in required:
                        missing_peers.add((project, path, name, peers[name]))
                        continue
                    raise ValueError(f'{project}/{path}: missing required runtime dependency {name}')
                omitted.add((project, path, name))
            else:
                pending.append((project, target))
    ordered = sorted(packages.values(), key=lambda p: (p['name'], p['version'], p['resolved']))
    for package in ordered:
        package['locations'].sort()
    return {'schema': 1, 'root': 'applications/prns/app', 'packages': ordered,
            'unresolved_optional': [list(value) for value in sorted(omitted)],
            'unresolved_required_peers': [list(value) for value in sorted(missing_peers)],
            'unselected_optional_peers': [list(value[:3]) for value in sorted(optional_peers, key=str)
                                          if value[3] is None or (value[0], value[3]) not in visited]}


def identity(package: dict) -> str:
    return f"{package['name']}@{package['version']}"


def shipped_peer_gaps(closure: dict, shipped: set[str]) -> list[list[str]]:
    """Missing required peers of the app's own packages and of packages that ship.

    A locked package that no production bundle contains never loads its peers,
    so its missing peers cannot affect the app.
    """
    located = {location: identity(package) for package in closure['packages'] for location in package['locations']}
    gaps = []
    for gap in closure['unresolved_required_peers']:
        requester = located.get(f'{gap[0]}/{gap[1]}')
        if requester is None or requester in shipped:
            gaps.append(gap)
    return gaps


def by_identity(closure: dict) -> dict[str, dict]:
    """Map `name@version` to its one locked archive in the production closure."""
    result = {}
    for package in closure['packages']:
        key = identity(package)
        if key in result:
            raise ValueError(f'{key}: one name and version resolves to two different archives')
        result[key] = package
    return result


def _verify_integrity(content: bytes, integrity: str) -> None:
    if not isinstance(integrity, str) or not integrity.startswith('sha512-'):
        raise ValueError('npm archive lacks SHA-512 integrity')
    try:
        expected = base64.b64decode(integrity[7:], validate=True)
    except ValueError as error:
        raise ValueError('invalid npm archive integrity') from error
    if len(expected) != 64 or hashlib.sha512(content).digest() != expected:
        raise ValueError('npm archive differs from locked integrity')


def package_archive(package: dict, cache: Path) -> Path:
    """Fetch (or reuse) the locked registry archive and verify its integrity."""
    resolved = package['resolved']
    if not isinstance(resolved, str) or not resolved.startswith('https://registry.npmjs.org/'):
        raise ValueError('unreviewed npm archive source')
    cache.mkdir(parents=True, exist_ok=True)
    path = cache / (base64.b64decode(package['integrity'][7:], validate=True).hex() + '.tgz')
    if path.exists():
        _verify_integrity(path.read_bytes(), package['integrity'])
        return path
    with urllib.request.urlopen(resolved, timeout=60) as response:
        content = response.read(MAX_ARCHIVE_BYTES + 1)
    if len(content) > MAX_ARCHIVE_BYTES:
        raise ValueError('npm notice archive exceeds 100 MiB')
    _verify_integrity(content, package['integrity'])
    with tempfile.NamedTemporaryFile(dir=cache, delete=False) as temporary:
        temporary.write(content)
        staged = Path(temporary.name)
    staged.replace(path)
    return path


def _notice_member(name: str) -> bool:
    upper = PurePosixPath(name).name.upper()
    return any(upper == prefix or upper.startswith(prefix + '.') or upper.startswith(prefix + '-')
               for prefix in NOTICE_PREFIXES) or '.LICENSE.' in upper


def package_notices(archive: Path) -> str:
    """Every license/notice file the published archive carries, by archive path."""
    notices = []
    with tarfile.open(archive, 'r:gz') as source:
        for member in source:
            if not member.isfile() or not _notice_member(member.name):
                continue
            if member.size > MAX_NOTICE_BYTES:
                raise ValueError('npm notice exceeds 4 MiB')
            stream = source.extractfile(member)
            if stream is None:
                raise ValueError('npm notice member cannot be read')
            text = stream.read().decode('utf-8-sig').strip()
            if text:
                notices.append((member.name, text))
    if not notices:
        raise ValueError(f'package archive contains no license/notice text: {archive.name}')
    return '\n\n'.join(f'{name}\n\n{text}' for name, text in sorted(notices))


SOURCE_SUFFIXES = ('.js', '.cjs', '.mjs', '.jsx', '.ts', '.tsx')
SKIPPED_PARTS = {'__tests__', '__mocks__', '__fixtures__', 'test', 'tests', 'example', 'examples'}
NOTICE_COMMENT = re.compile(
    r'copyright|@license\b|\bSPDX-License-Identifier\b|\bpermission is hereby granted\b|\blicensed under\b',
    re.I)


TOOLING_TAG = re.compile(
    r'^[ \t]*(?:\*|//)?[ \t]*@(?:flow|format|noflow|generated|oncall|nolint|noformat|providesModule|'
    r'jest-environment|polyfill)\b.*$\n?', re.M)


def preserved_comments(source: str) -> set[str]:
    """License-bearing comments; minified Hermes bytecode does not keep them.

    Build-tool annotations (`@flow`, `@format`, ...) are dropped so the same
    copyright header is reproduced once per package, not once per file variant.
    """
    comments = re.findall(r'/\*[^*]*\*+(?:[^/*][^*]*\*+)*/|(?:^[ \t]*//[^\n]*\n?)+', source, flags=re.M)
    found = set()
    for comment in comments:
        if NOTICE_COMMENT.search(comment):
            text = TOOLING_TAG.sub('', comment.strip())
            found.add(re.sub(r'(?:\n[ \t]*\*[ \t]*)+(\n[ \t]*\*/)$', r'\1', text).strip())
    return found


def source_headers(archive: Path) -> list[str]:
    """License comments from every shipped-language source file in the archive.

    The selection is the whole published archive, not the files one export
    happens to import, so an app or SDK source edit cannot change the notices.
    """
    found = set()
    with tarfile.open(archive, 'r:gz') as source:
        for member in source:
            path = PurePosixPath(member.name)
            if (not member.isfile() or not path.name.endswith(SOURCE_SUFFIXES)
                    or path.name.endswith('.d.ts') or SKIPPED_PARTS.intersection(path.parts)
                    or member.size > MAX_NOTICE_BYTES):
                continue
            stream = source.extractfile(member)
            if stream is None:
                continue
            found.update(preserved_comments(stream.read().decode('utf-8', 'replace')))
    return sorted(found)


ADVISORY_EXCEPTIONS = Path('release/licenses/app-npm/advisory-exceptions.json')
ADVISORY_ID = re.compile(r'GHSA(-[23456789cfghjmpqrvwx]{4}){3}')


def advisory_exceptions(root: Path = ROOT) -> dict[str, dict]:
    """Recorded advisories in packages that are installed but never bundled, by GHSA ID."""
    document = json.loads((root / ADVISORY_EXCEPTIONS).read_text())
    if document.get('schema') != 1 or not isinstance(document.get('exceptions'), list):
        raise ValueError(f'{ADVISORY_EXCEPTIONS}: unsupported shape')
    result = {}
    for entry in document['exceptions']:
        if (not isinstance(entry, dict) or set(entry) != {'id', 'package', 'severity', 'reason'}
                or not ADVISORY_ID.fullmatch(str(entry['id'])) or not isinstance(entry['package'], str)
                or not isinstance(entry['reason'], str) or not entry['reason'].strip() or entry['id'] in result):
            raise ValueError(f'{ADVISORY_EXCEPTIONS}: invalid or repeated exception {entry!r}')
        result[entry['id']] = entry
    return result


def reported_advisories(report: dict) -> set[tuple[str, str]]:
    """(advisory ID, package name) pairs from `npm audit --json` output."""
    found = set()
    for vulnerability in report.get('vulnerabilities', {}).values():
        for via in vulnerability.get('via', []):
            if isinstance(via, dict):
                found.add((str(via.get('url', '')).rsplit('/', 1)[-1], str(via.get('name'))))
    return found


def unexcepted_advisories(found: set[tuple[str, str]], exceptions: dict[str, dict],
                          shipped_names: set[str]) -> list[str]:
    """Advisories without a matching exception, or whose package ships in a bundle."""
    problems = []
    for advisory, name in sorted(found):
        exception = exceptions.get(advisory)
        if exception is None or exception['package'] != name:
            problems.append(f'{advisory} in {name} has no recorded exception')
        elif name in shipped_names:
            problems.append(f'{advisory} in {name}: {name} ships in a production bundle, so its exception does not apply')
    return problems


def audit_advisories(closure: dict, output: Path, exceptions: dict[str, dict] | None = None,
                     shipped_names: set[str] = frozenset()) -> set[tuple[str, str]]:
    """Let pinned npm match advisories for every reachable exact package version.

    The temporary graph makes all reviewed identities direct production entries,
    including workspace peers npm marked `dev` and source-linked dependencies.
    It performs no install/resolution and never changes a source lockfile.
    """
    dependencies = {}
    packages = {}
    for index, package in enumerate(closure['packages']):
        alias = f'audited-{index}'
        dependencies[alias] = f'npm:{package["name"]}@{package["version"]}'
        packages[f'node_modules/{alias}'] = {key: package[key] for key in
                                             ('name', 'version', 'resolved', 'integrity', 'license')}
    manifest = {'name': 'prns-chat-production-audit', 'version': '0.0.0', 'private': True,
                'dependencies': dependencies}
    lock = {'name': manifest['name'], 'version': manifest['version'], 'lockfileVersion': 3,
            'requires': True, 'packages': {'': manifest, **packages}}
    with tempfile.TemporaryDirectory(prefix='prns-app-npm-audit-') as temporary:
        path = Path(temporary)
        (path / 'package.json').write_text(json.dumps(manifest))
        (path / 'package-lock.json').write_text(json.dumps(lock))
        before = (path / 'package-lock.json').read_bytes()
        result = subprocess.run(['npm', 'audit', '--package-lock-only', '--ignore-scripts', '--omit=dev', '--json'],
                                cwd=path, text=True, capture_output=True, timeout=180)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(result.stdout)
        output.with_suffix('.stderr.log').write_text(result.stderr)
        if (path / 'package-lock.json').read_bytes() != before:
            raise ValueError('npm audit unexpectedly changed its exact-version input')
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        report = None
    found = reported_advisories(report) if isinstance(report, dict) and 'error' not in report else set()
    if result.returncode and not found:
        raise ValueError(f'app npm advisory audit failed ({result.returncode}); see {output}')
    problems = unexcepted_advisories(found, exceptions or {}, set(shipped_names))
    if problems:
        raise ValueError('app npm advisory audit:\n' + '\n'.join(problems) + f'\nsee {output}')
    return found


def license_permitted(expression: str, allowed: set[str]) -> bool:
    """Evaluate SPDX AND/OR/WITH without approving a new license identifier."""
    if not isinstance(expression, str):
        return False
    tokens = re.findall(r'[A-Za-z0-9.+-]+|[()]', expression)
    if ''.join(tokens) != re.sub(r'\s+', '', expression):
        return False
    index = 0

    def atom():
        nonlocal index
        if index >= len(tokens):
            raise ValueError('missing SPDX operand')
        name = tokens[index]
        index += 1
        if name == '(':
            value = disjunction()
            if index >= len(tokens) or tokens[index] != ')':
                raise ValueError('unclosed SPDX expression')
            index += 1
            return value
        if name in {'AND', 'OR', 'WITH', ')'}:
            raise ValueError('invalid SPDX operand')
        if index < len(tokens) and tokens[index] == 'WITH':
            index += 1
            if index >= len(tokens) or tokens[index] in {'AND', 'OR', 'WITH', '(', ')'}:
                raise ValueError('missing SPDX exception')
            name += ' WITH ' + tokens[index]
            index += 1
        return name in allowed

    def conjunction():
        nonlocal index
        value = atom()
        while index < len(tokens) and tokens[index] == 'AND':
            index += 1
            right = atom()
            value = value and right
        return value

    def disjunction():
        nonlocal index
        value = conjunction()
        while index < len(tokens) and tokens[index] == 'OR':
            index += 1
            right = conjunction()
            value = value or right
        return value

    try:
        result = disjunction()
        return index == len(tokens) and result
    except (ValueError, RecursionError):
        return False


def permitted(package: dict, allowed: set[str]) -> bool:
    return license_permitted(package['license'], allowed) or reviewed_mobile_runtime_license(
        package['name'], package['version'], package['license'], package['integrity'], package['resolved'])


def main() -> int:
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['closure', 'advisories'])
    parser.add_argument('--output', type=Path,
                        default=ROOT / 'validation-artifacts/results/app-npm-advisories/audit.json')
    args = parser.parse_args()
    closure = app_closure(ROOT)
    if args.command == 'closure':
        print(json.dumps(closure, indent=2))
        return 0
    import npm_inventory
    shipped = {entry for entries in npm_inventory.read_allowlist(ROOT).values() for entry in entries}
    gaps = shipped_peer_gaps(closure, shipped)
    if gaps:
        raise ValueError('missing required peers: ' + json.dumps(gaps))
    found = audit_advisories(closure, args.output, advisory_exceptions(ROOT),
                             {entry.rsplit('@', 1)[0] for entry in shipped})
    excepted = ', '.join(f'{advisory} ({name})' for advisory, name in sorted(found))
    print(f"No unrecorded advisories in {len(closure['packages'])} production npm packages"
          + (f'; recorded exceptions in packages that do not ship: {excepted}' if found else ''))
    return 0


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, ValueError) as error:
        raise SystemExit(f'App npm closure: {error}')
