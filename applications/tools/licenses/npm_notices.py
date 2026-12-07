"""Generate the in-app npm notices from the shipped-package allowlist and the lockfiles.

For each platform, every `name@version` in `release/licenses/app-npm/shipped-packages.json`
selects its one archive in the locked production closure. The notice text comes
from that integrity-checked registry archive: its license and notice files, the
license comments in its source files, the reviewed fallbacks in `provenance.json`
and the embedded-component texts in `embedded-sources.json`. Nothing here reads
app or SDK sources, so editing them never changes the generated notices.

    npm_notices.py --write   regenerate applications/prns/app/assets/licenses/npm-{android,ios}.txt
    npm_notices.py --check   regenerate in memory and compare with the committed assets
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import sys
import tomllib

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import npm_closure  # noqa: E402
import npm_inventory  # noqa: E402

ROOT = npm_closure.ROOT
EVIDENCE = Path('release/licenses/app-npm')
PROVENANCE = EVIDENCE / 'provenance.json'
EMBEDDED = EVIDENCE / 'embedded-sources.json'
ASSETS = Path('applications/prns/app/assets/licenses')


def asset(platform: str) -> Path:
    return ASSETS / f'npm-{platform}.txt'


def _evidence_text(root: Path, relative: str, sha256: str) -> str:
    directory = (root / EVIDENCE).resolve()
    path = (root / relative).resolve()
    if not path.is_relative_to(directory):
        raise ValueError(f'npm notice evidence path escapes {EVIDENCE}: {relative}')
    raw = path.read_bytes()
    if hashlib.sha256(raw).hexdigest() != sha256:
        raise ValueError(f'npm license evidence changed: {relative}')
    return raw.decode('utf-8-sig').strip()


def fallbacks(root: Path) -> dict[tuple[str, str, str], dict]:
    source = json.loads((root / PROVENANCE).read_text())
    if source.get('schema') != 1:
        raise ValueError('unsupported npm license provenance schema')
    result = {}
    for item in source['packages']:
        key = item['name'], item['version'], item['integrity']
        if key in result:
            raise ValueError('duplicate npm notice provenance')
        if not isinstance(item.get('texts'), list) or not isinstance(item.get('unresolved'), list):
            raise ValueError('malformed npm license fallback evidence')
        result[key] = item
    return result


def embedded_components(root: Path) -> list[dict]:
    components = json.loads((root / EMBEDDED).read_text())
    if not isinstance(components, list):
        raise ValueError('embedded npm component evidence must be a list')
    return components


def allowed_licenses(root: Path) -> set[str]:
    return set(tomllib.loads((root / 'deny.toml').read_text())['licenses']['allow'])


def package_record(root: Path, package: dict, archive: Path, fallback: dict | None,
                   embedded: list[dict], allowed: set[str]) -> dict:
    """One shipped package: its notice texts and any unresolved attribution or policy issue."""
    texts, issues = [], []
    try:
        texts.append({'source': package['resolved'], 'text': npm_closure.package_notices(archive)})
    except ValueError as error:
        if fallback is None:
            issues.append(str(error).split(':', 1)[0])
    if fallback is not None:
        issues.extend(fallback['unresolved'])
        texts.extend({'source': item['source'], 'text': _evidence_text(root, item['path'], item['sha256'])}
                     for item in fallback['texts'])
    for header in npm_closure.source_headers(archive):
        texts.append({'source': package['resolved'] + ' (published source notices)', 'text': header})
    for component in embedded:
        if component['integrity'] != package['integrity']:
            continue
        if not npm_closure.license_permitted(component['license'], allowed - {'MPL-2.0'}):
            issues.append(f"embedded {component['component']} needs separate review for {component['license']!r}")
        for item in component['texts']:
            relative = (EVIDENCE / 'texts' / item['sha256']).with_suffix('.txt').as_posix()
            texts.append({'source': f"{component['component']} — {item['source']}",
                          'text': _evidence_text(root, relative, item['sha256'])})
    if not npm_closure.permitted(package, allowed):
        issues.append(f"the repository license policy does not permit {package['license']!r}")
    # MPL code ships only with verified corresponding source and the local patch.
    license_ = package['license']
    mpl = (not npm_closure.license_permitted(license_, allowed - {'MPL-2.0'})
           and (license_ == 'MPL-2.0' or npm_closure.license_permitted(license_, allowed)))
    reviewed = npm_closure.reviewed_mobile_runtime_license(
        package['name'], package['version'], license_, package['integrity'], package['resolved'])
    if mpl and not reviewed:
        issues.append('shipped MPL component requires verified corresponding source and modification notices')
    if not texts and not issues:
        issues.append('no verified license text or unresolved attribution evidence')
    unique = []
    for item in texts:
        if all(item['text'] != seen['text'] for seen in unique):
            unique.append(item)
    return dict(package, texts=unique, issues=issues, mpl=mpl and reviewed)


def report(root: Path, cache: Path, platform: str) -> dict:
    closure = npm_closure.app_closure(root)
    locked = npm_closure.by_identity(closure)
    shipped = npm_inventory.read_allowlist(root)[platform]
    evidence, embedded, allowed = fallbacks(root), embedded_components(root), allowed_licenses(root)
    records, issues, mpl = [], [], set()
    for entry in shipped:
        package = locked.get(entry)
        if package is None:
            issues.append(f'{entry}: allowlisted package is not in the locked production closure')
            continue
        archive = npm_closure.package_archive(package, cache)
        record = package_record(root, package, archive,
                                evidence.get((package['name'], package['version'], package['integrity'])),
                                embedded, allowed)
        issues.extend(f'{entry}: {issue}' for issue in record['issues'])
        if record['mpl']:
            mpl.add(package['name'])
        records.append(record)
    issues.extend(f'{project}/{requester}: missing required peer {name}@{requirement}'
                  for project, requester, name, requirement in npm_closure.shipped_peer_gaps(closure, set(shipped)))
    return {'platform': platform, 'packages': records, 'mpl': sorted(mpl), 'issues': issues}


def corresponding_source_lines(names: list[str]) -> list[str]:
    if not names:
        return []
    sys.path.insert(0, str(ROOT / 'tools/uniffi'))
    import runtime_notices
    evidence = runtime_notices.evidence()
    runtime_notices.verify_policy(evidence)
    lines = runtime_notices.recipient_source_lines(evidence, set(names))
    if not lines:
        raise ValueError('missing recipient source offer for the shipped MPL runtime')
    return lines


def render(report_: dict, source_lines: list[str]) -> str:
    if report_['issues']:
        raise ValueError(f"{report_['platform']} npm attribution or license review is unresolved:\n"
                         + '\n'.join(report_['issues']))
    lines = []
    for package in report_['packages']:
        lines.extend([f"{package['name']} {package['version']} ({package['license']})", package['resolved']])
        for notice in package['texts']:
            lines.extend(['', notice['source'], notice['text']])
        lines.extend(['', ''])
    lines.extend(source_lines)
    return '\n'.join(lines).rstrip() + '\n'


def generate(root: Path, cache: Path) -> dict[str, str]:
    reports = {platform: report(root, cache, platform) for platform in npm_inventory.PLATFORMS}
    source_lines = corresponding_source_lines(sorted({name for item in reports.values() for name in item['mpl']}))
    return {platform: render(item, source_lines if item['mpl'] else []) for platform, item in reports.items()}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--write', action='store_true')
    mode.add_argument('--check', action='store_true')
    args = parser.parse_args()
    cache = Path(os.environ.get('npm_config_cache', Path.home() / '.npm')) / 'prns-notice-archives'
    documents = generate(ROOT, cache)
    stale = []
    for platform, text in documents.items():
        path = ROOT / asset(platform)
        if args.write:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding='utf-8', newline='\n')
        elif not path.is_file() or path.read_text(encoding='utf-8') != text:
            stale.append(asset(platform).as_posix())
    if stale:
        print('Stale npm notices: ' + ', '.join(stale) +
              '. Regenerate with ./tools/prns run repo.app.licenses.generate', file=sys.stderr)
        return 1
    print(('Wrote' if args.write else 'Verified') + ' the Android and iOS npm notices')
    return 0


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, ValueError, KeyError) as error:
        raise SystemExit(f'App npm notices: {error}')
