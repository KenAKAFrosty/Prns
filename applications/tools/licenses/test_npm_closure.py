from __future__ import annotations

import base64
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest import mock

import npm_closure


def registry(name, version='1.0.0', **fields):
    return {'version': version, 'license': 'MIT',
            'resolved': f'https://registry.npmjs.org/{name}/-/{name}-{version}.tgz',
            'integrity': 'sha512-' + base64.b64encode(b'x' * 64).decode(), **fields}


def archive(path: Path, members: dict[str, bytes]) -> Path:
    with tarfile.open(path, 'w:gz') as output:
        for name, content in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(content)
            output.addfile(info, io.BytesIO(content))
    return path


class ClosureFixture(unittest.TestCase):
    """A small applications + prns-js lock pair with the real source-package layout."""

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.app = {
            '': {'name': 'installer', 'devDependencies': {'dev-tool': '1'}},
            'prns/app': {'name': '@prns/app', 'dependencies': {'sdk': '*', 'ordinary': '*'}},
            'prns/bindings': {'name': '@prns/app-bindings'},
            'prns/platform': {'name': '@prns/app-platform'},
            'target/expo-sdk': {'name': 'sdk', 'peerDependencies': {'runtime': '1', 'personal-rns': '1'}},
            'node_modules/sdk': {'link': True, 'resolved': 'target/expo-sdk'},
            'node_modules/personal-rns': {'link': True, 'resolved': '../prns-js'},
            'node_modules/runtime': registry('runtime', dev=True),
            'node_modules/ordinary': registry('ordinary'),
            'node_modules/dev-tool': registry('dev-tool', dev=True),
        }
        self.js = {
            '': {'name': 'personal-rns', 'dependencies': {'casework': '1'},
                 'optionalDependencies': {'native-platform': '1'},
                 'peerDependencies': {'framework': '1'}, 'peerDependenciesMeta': {'framework': {'optional': True}}},
            'node_modules/casework': registry('casework'),
            'node_modules/native-platform': {'optional': True},
            'node_modules/framework': registry('framework', dev=True, dependencies={'dev-tool': '*'}),
            'node_modules/dev-tool': registry('dev-tool', dev=True),
        }
        self.write()

    def write(self):
        for project, packages in [('applications', self.app), ('prns-js', self.js)]:
            (self.root / project).mkdir(exist_ok=True)
            (self.root / project / 'package.json').write_text(json.dumps(packages['']))
            (self.root / project / 'package-lock.json').write_text(
                json.dumps({'lockfileVersion': 3, 'packages': packages}))
        for path, source in npm_closure.SOURCE_MANIFESTS.items():
            file = self.root / source
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(json.dumps(self.app[path]))


class AppClosureTests(ClosureFixture):
    def test_runtime_peers_and_linked_source_deps_ignore_incorrect_dev_bits(self):
        result = npm_closure.app_closure(self.root)
        self.assertEqual({p['name'] for p in result['packages']}, {'runtime', 'ordinary', 'casework'})
        self.assertEqual(result['unresolved_optional'], [['prns-js', '', 'native-platform']])
        self.assertEqual(result['unselected_optional_peers'], [['prns-js', '', 'framework']])
        self.assertFalse((self.root / 'applications/target/expo-sdk/package.json').exists())

    def test_missing_required_peer_is_recorded_not_treated_as_optional(self):
        del self.app['node_modules/runtime']
        self.write()
        result = npm_closure.app_closure(self.root)
        self.assertEqual(result['unresolved_required_peers'],
                         [['applications', 'target/expo-sdk', 'runtime', '1']])

    def test_missing_runtime_dependency_still_fails_collection(self):
        del self.app['node_modules/ordinary']
        self.write()
        with self.assertRaisesRegex(ValueError, 'missing required runtime dependency ordinary'):
            npm_closure.app_closure(self.root)

    def test_parent_optional_peer_does_not_waive_required_child_peer(self):
        self.app['prns/app']['dependencies']['router'] = '*'
        self.app['node_modules/router'] = registry('router', dependencies={'drawer': '*'},
            peerDependencies={'gesture': '*'}, peerDependenciesMeta={'gesture': {'optional': True}})
        self.app['node_modules/drawer'] = registry('drawer', peerDependencies={'gesture': '>=2'})
        self.write()
        result = npm_closure.app_closure(self.root)
        self.assertEqual(result['unresolved_required_peers'],
                         [['applications', 'node_modules/drawer', 'gesture', '>=2']])

    def test_absent_optional_peer_is_not_a_required_peer_failure(self):
        self.app['node_modules/ordinary'].update(peerDependencies={'gesture': '*'},
                                                 peerDependenciesMeta={'gesture': {'optional': True}})
        self.write()
        self.assertEqual(npm_closure.app_closure(self.root)['unresolved_required_peers'], [])

    def test_source_sdk_declarations_cannot_drift_from_staged_lock_metadata(self):
        path = self.root / 'prns-expo/package.json'
        changed = json.loads(path.read_text())
        changed['peerDependencies']['new-runtime'] = '1'
        path.write_text(json.dumps(changed))
        with self.assertRaisesRegex(ValueError, 'peerDependencies disagrees'):
            npm_closure.app_closure(self.root)

    def test_nested_resolution_keeps_both_exact_versions(self):
        self.app['node_modules/ordinary']['dependencies'] = {'runtime': '2'}
        self.app['node_modules/ordinary/node_modules/runtime'] = registry('runtime', '2.0.0')
        self.write()
        result = npm_closure.app_closure(self.root)
        self.assertEqual({p['version'] for p in result['packages'] if p['name'] == 'runtime'}, {'1.0.0', '2.0.0'})
        self.assertIn('runtime@2.0.0', npm_closure.by_identity(result))

    def test_one_identity_with_two_archives_is_ambiguous(self):
        self.app['node_modules/ordinary']['dependencies'] = {'runtime': '1'}
        other = registry('runtime', dev=True)
        other['integrity'] = 'sha512-' + base64.b64encode(b'y' * 64).decode()
        self.app['node_modules/ordinary/node_modules/runtime'] = other
        self.write()
        with self.assertRaisesRegex(ValueError, 'two different archives'):
            npm_closure.by_identity(npm_closure.app_closure(self.root))

    def test_arbitrary_link_or_missing_registry_integrity_fails_closed(self):
        self.app['node_modules/sdk']['resolved'] = '../../other/generated-sdk'
        self.write()
        with self.assertRaisesRegex(ValueError, 'unreviewed source link'):
            npm_closure.app_closure(self.root)
        self.app['node_modules/sdk']['resolved'] = 'target/expo-sdk'
        del self.app['node_modules/ordinary']['integrity']
        self.write()
        with self.assertRaisesRegex(ValueError, 'registry source/integrity'):
            npm_closure.app_closure(self.root)

    def test_local_archives_cannot_replace_registry_runtime_inputs(self):
        self.app['node_modules/runtime']['resolved'] = 'file:runtime.tgz'
        self.write()
        with self.assertRaisesRegex(ValueError, 'registry source/integrity'):
            npm_closure.app_closure(self.root)

    def test_installed_registry_optional_peer_is_included_even_if_marked_dev(self):
        self.app['node_modules/ordinary']['peerDependencies'] = {'optional-runtime': '*'}
        self.app['node_modules/ordinary']['peerDependenciesMeta'] = {'optional-runtime': {'optional': True}}
        self.app['node_modules/optional-runtime'] = registry('optional-runtime', dev=True)
        self.write()
        self.assertIn('optional-runtime', {p['name'] for p in npm_closure.app_closure(self.root)['packages']})


class ArchiveAndAdvisoryTests(unittest.TestCase):
    def test_archive_integrity_is_checked_before_reading_and_on_cache_reuse(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            content = b'locked archive bytes'
            package = {'resolved': 'https://registry.npmjs.org/runtime/-/runtime-1.0.0.tgz',
                       'integrity': 'sha512-' + base64.b64encode(hashlib.sha512(content).digest()).decode()}
            with mock.patch.object(npm_closure.urllib.request, 'urlopen', return_value=io.BytesIO(content)) as fetch:
                path = npm_closure.package_archive(package, root / 'cache')
                self.assertEqual(path.read_bytes(), content)
                self.assertEqual(npm_closure.package_archive(package, root / 'cache'), path)
                self.assertEqual(fetch.call_count, 1)
            path.write_bytes(b'different')
            with self.assertRaisesRegex(ValueError, 'differs'):
                npm_closure.package_archive(package, root / 'cache')
            with self.assertRaisesRegex(ValueError, 'unreviewed npm archive source'):
                npm_closure.package_archive(dict(package, resolved='file:archive.tgz'), root / 'cache')

    def test_bundled_license_and_unlicense_names_are_preserved_without_extraction(self):
        with tempfile.TemporaryDirectory() as directory:
            path = archive(Path(directory) / 'archive.tgz', {
                'package/dist/code.js.LICENSE.txt': b'reproduced terms',
                'package/UNLICENSE': b'public domain declaration'})
            text = npm_closure.package_notices(path)
            self.assertIn('reproduced terms', text)
            self.assertIn('public domain declaration', text)
            self.assertEqual(list(Path(directory).iterdir()), [path])

    def test_no_license_text_is_an_error_not_an_inferred_license(self):
        with tempfile.TemporaryDirectory() as directory:
            path = archive(Path(directory) / 'archive.tgz', {})
            with self.assertRaisesRegex(ValueError, 'no license/notice'):
                npm_closure.package_notices(path)

    def test_source_headers_cover_the_whole_archive_once_per_header(self):
        header = b'/**\n * Copyright (c) Example\n *\n * @flow strict\n * @format\n */\n'
        other = b'/**\n * Copyright (c) Example\n *\n * @noflow\n */\n'
        with tempfile.TemporaryDirectory() as directory:
            path = archive(Path(directory) / 'archive.tgz', {
                'package/lib/a.js': header + b'export const a = 1;\n',
                'package/lib/unused/b.js': other + b'// licensed under the MIT license\nexport {};\n',
                'package/lib/types.d.ts': b'/* Copyright (c) Types */',
                'package/__tests__/c.js': b'/* Copyright (c) Test fixture */',
                'package/README.md': b'Copyright (c) Readme'})
            headers = npm_closure.source_headers(path)
        self.assertIn('/**\n * Copyright (c) Example\n */', headers)
        self.assertIn('// licensed under the MIT license', headers)
        self.assertFalse(any('Types' in h or 'Test fixture' in h or 'Readme' in h for h in headers))
        self.assertEqual(len([h for h in headers if 'Example' in h]), 1)

    def test_audit_uses_exact_production_identities_and_preserves_failures(self):
        closure = {'packages': [dict(name='runtime', **registry('runtime', dev=True))]}
        seen = []

        def run(command, **kwargs):
            seen.append(command)
            lock = json.loads((kwargs['cwd'] / 'package-lock.json').read_text())
            package = lock['packages']['node_modules/audited-0']
            self.assertEqual((package['name'], package['version']), ('runtime', '1.0.0'))
            self.assertNotIn('dev', package)
            self.assertIn('--package-lock-only', command)
            self.assertIn('--ignore-scripts', command)
            return subprocess.CompletedProcess(command, 1, '{"vulnerabilities":{"runtime":{}}}', '')
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(npm_closure.subprocess, 'run', side_effect=run):
            output = Path(directory) / 'audit.json'
            with self.assertRaisesRegex(ValueError, 'advisory audit failed'):
                npm_closure.audit_advisories(closure, output)
            self.assertIn('vulnerabilities', output.read_text())
        self.assertEqual(len(seen), 1)


class AdvisoryExceptionTests(unittest.TestCase):
    def report(self, *pairs):
        return {'vulnerabilities': {name: {'via': [{'name': name, 'url': f'https://github.com/advisories/{advisory}'}]}
                                    for advisory, name in pairs}}

    def test_an_excepted_advisory_in_a_package_that_does_not_ship_passes(self):
        found = npm_closure.reported_advisories(self.report(('GHSA-c6wh-w8c3-cv3g', 'glob')))
        exceptions = {'GHSA-c6wh-w8c3-cv3g': {'package': 'glob'}}
        self.assertEqual(npm_closure.unexcepted_advisories(found, exceptions, {'react'}), [])

    def test_an_unrecorded_advisory_or_a_shipped_package_fails(self):
        found = npm_closure.reported_advisories(self.report(('GHSA-c6wh-w8c3-cv3g', 'glob'),
                                                            ('GHSA-g3hv-75wg-m249', 'minimatch')))
        exceptions = {'GHSA-c6wh-w8c3-cv3g': {'package': 'glob'}}
        problems = npm_closure.unexcepted_advisories(found, exceptions, {'glob'})
        self.assertEqual(len(problems), 2)
        self.assertIn('ships in a production bundle', problems[0])
        self.assertIn('GHSA-g3hv-75wg-m249 in minimatch has no recorded exception', problems[1])

    def test_an_exception_names_its_package(self):
        found = npm_closure.reported_advisories(self.report(('GHSA-c6wh-w8c3-cv3g', 'minimatch')))
        self.assertEqual(len(npm_closure.unexcepted_advisories(found, {'GHSA-c6wh-w8c3-cv3g': {'package': 'glob'}}, set())), 1)

    def test_the_recorded_exceptions_are_well_formed(self):
        exceptions = npm_closure.advisory_exceptions()
        self.assertTrue(exceptions)
        self.assertTrue(all(entry['severity'] == 'moderate' for entry in exceptions.values()))

    def test_audit_returns_excepted_findings(self):
        closure = {'packages': [dict(name='glob', **registry('glob'))]}
        report = json.dumps(self.report(('GHSA-c6wh-w8c3-cv3g', 'glob')))
        with tempfile.TemporaryDirectory() as directory, mock.patch.object(
                npm_closure.subprocess, 'run', return_value=subprocess.CompletedProcess([], 1, report, '')):
            found = npm_closure.audit_advisories(closure, Path(directory) / 'audit.json',
                                                 {'GHSA-c6wh-w8c3-cv3g': {'package': 'glob'}}, {'react'})
        self.assertEqual(found, {('GHSA-c6wh-w8c3-cv3g', 'glob')})


class ShippedPeerTests(unittest.TestCase):
    def test_only_the_app_and_shipped_packages_need_their_required_peers(self):
        closure = {'packages': [dict(name='drawer', locations=['applications/node_modules/drawer'], **registry('drawer')),
                                dict(name='screens', locations=['applications/node_modules/screens'], **registry('screens'))],
                   'unresolved_required_peers': [['applications', 'node_modules/drawer', 'gesture', '>=2'],
                                                 ['applications', 'node_modules/screens', 'react', '*'],
                                                 ['applications', 'prns/app', 'peer', '*']]}
        self.assertEqual(npm_closure.shipped_peer_gaps(closure, {'screens@1.0.0'}),
                         [['applications', 'node_modules/screens', 'react', '*'], ['applications', 'prns/app', 'peer', '*']])


class LicensePolicyTests(unittest.TestCase):
    def test_compound_spdx_uses_existing_permissions_without_new_exceptions(self):
        allowed = {'MIT', 'Apache-2.0', 'BSD-3-Clause', 'Apache-2.0 WITH LLVM-exception'}
        for expression in ('MIT OR Apache-2.0', '(MIT AND Apache-2.0)',
                           '(BSD-3-Clause OR GPL-2.0)', 'Apache-2.0 WITH LLVM-exception',
                           'MPL-2.0 AND GPL-2.0 OR MIT'):
            self.assertTrue(npm_closure.license_permitted(expression, allowed), expression)
        for expression in ('MIT AND MPL-2.0', 'MPL-2.0', 'MIT; rm', 'MIT OR',
                           'MIT WITH unknown', '(MIT', 'MIT Apache-2.0'):
            self.assertFalse(npm_closure.license_permitted(expression, allowed), expression)


if __name__ == '__main__':
    unittest.main()
