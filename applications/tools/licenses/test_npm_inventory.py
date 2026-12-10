from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import npm_inventory
from test_npm_closure import ClosureFixture, registry


class NormalizeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def test_metro_server_root_absolute_and_virtual_sources(self):
        root = self.root
        self.assertEqual(npm_inventory.normalize(root, '/node_modules/react/index.js'),
                         'applications/node_modules/react/index.js')
        self.assertEqual(npm_inventory.normalize(root, '/prns/app/src/App.tsx'), 'applications/prns/app/src/App.tsx')
        self.assertEqual(npm_inventory.normalize(root, '/../prns-js/dist/remote-control.generated.js'),
                         'prns-js/dist/remote-control.generated.js')
        self.assertEqual(npm_inventory.normalize(root, f'{root}/applications/prns/app/app/_layout.tsx'),
                         'applications/prns/app/app/_layout.tsx')
        for source in ('\0polyfill:external-require', '__prelude__', '/prns/app/app?ctx=0123abcd'):
            self.assertIsNone(npm_inventory.normalize(root, source), source)
        with self.assertRaisesRegex(ValueError, 'escapes'):
            npm_inventory.normalize(root, '/../../etc/passwd')

    def test_a_source_outside_the_server_root_is_found_from_the_repository_root(self):
        (self.root / 'prns-js/dist').mkdir(parents=True)
        (self.root / 'prns-js/dist/remote-control.generated.js').write_text('')
        self.assertEqual(npm_inventory.normalize(self.root, '/prns-js/dist/remote-control.generated.js'),
                         'prns-js/dist/remote-control.generated.js')
        # A file inside the workspace keeps its workspace path.
        self.assertEqual(npm_inventory.normalize(self.root, '/target/expo-sdk/dist/index.native.js'),
                         'applications/target/expo-sdk/dist/index.native.js')

    def test_relative_sources_prefer_existing_files(self):
        (self.root / 'applications/prns/app/src').mkdir(parents=True)
        (self.root / 'applications/prns/app/src/App.tsx').write_text('')
        self.assertEqual(npm_inventory.normalize(self.root, 'src/App.tsx'), 'applications/prns/app/src/App.tsx')
        self.assertEqual(npm_inventory.normalize(self.root, 'App.tsx', 'src'), 'applications/prns/app/src/App.tsx')

    def test_npm_root_handles_scopes_and_nesting(self):
        self.assertEqual(npm_inventory.npm_root('applications/node_modules/@expo/vector-icons/build/a.js'),
                         'applications/node_modules/@expo/vector-icons')
        self.assertEqual(npm_inventory.npm_root('applications/node_modules/a/node_modules/b/index.js'),
                         'applications/node_modules/a/node_modules/b')
        self.assertIsNone(npm_inventory.npm_root('applications/prns/app/src/App.tsx'))
        with self.assertRaisesRegex(ValueError, 'missing npm file path'):
            npm_inventory.npm_root('applications/node_modules/@scope/name')


class ClassifyTests(ClosureFixture):
    def closure(self):
        return npm_inventory.npm_closure.app_closure(self.root)

    def test_identities_come_from_the_locked_closure(self):
        self.app['node_modules/ordinary']['dependencies'] = {'runtime': '2'}
        self.app['node_modules/ordinary/node_modules/runtime'] = registry('runtime', '2.0.0')
        self.write()
        identities, first_party = npm_inventory.classify({
            'applications/node_modules/ordinary/index.js',
            'applications/node_modules/ordinary/node_modules/runtime/lib/x.js',
            'applications/node_modules/runtime/assets/icon.png',
            'prns-js/node_modules/casework/index.js',
            'applications/prns/app/src/App.tsx',
            'applications/target/expo-sdk/src/index.ts',
        }, self.closure())
        self.assertEqual(identities, {'ordinary@1.0.0', 'runtime@2.0.0', 'runtime@1.0.0', 'casework@1.0.0'})
        self.assertEqual(first_party, {'applications/prns/app/src/App.tsx', 'applications/target/expo-sdk/src/index.ts'})

    def test_unlocked_unclassified_or_vendored_sources_fail(self):
        closure = self.closure()
        for path, message in (('applications/node_modules/dev-only/index.js', 'outside the locked production'),
                              ('applications/node_modules/dev-tool/index.js', 'outside the locked production'),
                              ('elsewhere/code.js', 'unclassified'),
                              ('applications/prns/app/src/vendor/copied.js', 'embedded third-party')):
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, message):
                npm_inventory.classify({path}, closure)


class AllowlistTests(unittest.TestCase):
    def test_new_packages_fail_and_unused_entries_only_warn(self):
        allowed = {'android': ['a@1.0.0', 'b@1.0.0'], 'ios': ['a@1.0.0']}
        shipped = {'android': ['a@1.0.0', 'c@2.0.0'], 'ios': ['a@1.0.0']}
        unlisted, unused = npm_inventory.compare(allowed, shipped)
        self.assertEqual(unlisted, ['android: c@2.0.0'])
        self.assertEqual(unused, ['android: b@1.0.0'])

    def test_allowlist_is_sorted_unique_and_round_trips(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path = root / npm_inventory.ALLOWLIST
            path.parent.mkdir(parents=True)
            path.write_text(npm_inventory.allowlist_document(
                {'android': ['b@1.0.0', '@scope/a@2.0.0-rc.1'], 'ios': []}))
            self.assertEqual(npm_inventory.read_allowlist(root),
                             {'android': ['@scope/a@2.0.0-rc.1', 'b@1.0.0'], 'ios': []})
            document = json.loads(path.read_text())
            for entries in (['b@1', 'a@1'], ['a@1', 'a@1'], ['no-version']):
                document['platforms']['ios'] = entries
                path.write_text(json.dumps(document))
                with self.subTest(entries=entries), self.assertRaisesRegex(ValueError, 'sorted unique'):
                    npm_inventory.read_allowlist(root)

    def test_committed_allowlist_is_well_formed(self):
        platforms = npm_inventory.read_allowlist()
        self.assertTrue(platforms['android'] and platforms['ios'])
        self.assertEqual((npm_inventory.ROOT / npm_inventory.ALLOWLIST).read_text(),
                         npm_inventory.allowlist_document(platforms))


class ExportTests(ClosureFixture):
    def export_directory(self, platform, sources, assets=()):
        out = self.root / 'out' / platform
        bundle = f'_expo/static/js/{platform}/entry-0123.hbc'
        (out / bundle).parent.mkdir(parents=True)
        (out / bundle).write_bytes(npm_inventory.HERMES_MAGIC + b'bytecode')
        (out / (bundle + '.map')).write_text(json.dumps({'version': 3, 'sections': [
            {'offset': {'line': 0, 'column': 0}, 'map': {'version': 3, 'sources': sources, 'mappings': ''}}]}))
        (out / 'metadata.json').write_text(json.dumps({'fileMetadata': {platform: {'bundle': bundle}}}))
        (out / 'assetmap.json').write_text(json.dumps({'h': {'files': list(assets)}}))
        return out

    def test_export_paths_read_the_map_and_asset_origins(self):
        out = self.export_directory('ios', ['/node_modules/ordinary/index.js', '/prns/app/src/App.tsx', '__prelude__'],
                                    [f'{self.root}/applications/node_modules/runtime/assets/x.png'])
        paths = npm_inventory.export_paths(self.root, 'ios', out)
        self.assertEqual(paths, {'applications/node_modules/ordinary/index.js', 'applications/prns/app/src/App.tsx',
                                 'applications/node_modules/runtime/assets/x.png'})
        identities, _ = npm_inventory.classify(paths, npm_inventory.npm_closure.app_closure(self.root))
        self.assertEqual(identities, {'ordinary@1.0.0', 'runtime@1.0.0'})

    def test_export_requires_hermes_bytecode(self):
        out = self.export_directory('android', [])
        bundle = next((out / '_expo/static/js/android').glob('*.hbc'))
        bundle.write_bytes(b'not bytecode')
        with self.assertRaisesRegex(ValueError, 'Hermes'):
            npm_inventory.export_paths(self.root, 'android', out)

    def test_inventory_runs_one_export_per_platform(self):
        calls = []

        def export(root, platform, out):
            calls.append(platform)
            self.export_directory(platform, ['/node_modules/ordinary/index.js', '/prns/app/src/App.tsx'])
            out.parent.mkdir(parents=True, exist_ok=True)
            (self.root / 'out' / platform).rename(out)
        with mock.patch.object(npm_inventory, 'export', side_effect=export):
            result = npm_inventory.inventory(self.root)
        self.assertEqual(calls, list(npm_inventory.PLATFORMS))
        self.assertEqual(result, {'android': ['ordinary@1.0.0'], 'ios': ['ordinary@1.0.0']})

    def test_release_map_must_ship_only_allowlisted_packages(self):
        path = self.root / npm_inventory.ALLOWLIST
        path.parent.mkdir(parents=True)
        path.write_text(npm_inventory.allowlist_document({'android': ['ordinary@1.0.0'], 'ios': []}))
        source_map = self.root / 'release.map'
        source_map.write_text(json.dumps({'version': 3, 'sources': ['/node_modules/ordinary/a.js'], 'mappings': ''}))
        self.assertEqual(npm_inventory.verify_map(self.root, 'android', source_map)['packages'], 1)
        with self.assertRaisesRegex(ValueError, 'missing from the allowlist'):
            npm_inventory.verify_map(self.root, 'ios', source_map)


if __name__ == '__main__':
    unittest.main()
