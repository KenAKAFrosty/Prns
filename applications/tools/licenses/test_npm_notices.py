from __future__ import annotations

import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import npm_inventory
import npm_notices
from test_npm_closure import ClosureFixture, archive, registry

ROOT = npm_notices.ROOT


class PackageRecordTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / npm_notices.EVIDENCE / 'texts').mkdir(parents=True)

    def evidence(self, text: bytes) -> tuple[str, str]:
        digest = hashlib.sha256(text).hexdigest()
        path = npm_notices.EVIDENCE / 'texts' / f'{digest}.txt'
        (self.root / path).write_bytes(text)
        return path.as_posix(), digest

    def test_archive_files_headers_and_embedded_components_are_collected(self):
        package = dict(name='router', **registry('router'))
        tgz = archive(self.root / 'router.tgz', {'package/LICENSE': b'MIT terms',
                                                  'package/build/fork/x.js': b'/* Copyright (c) Fork authors */'})
        path, digest = self.evidence(b'Embedded MIT terms')
        embedded = [{'integrity': package['integrity'], 'component': 'Forked library', 'license': 'MIT',
                     'paths': ['build/fork/**'], 'texts': [{'source': 'https://example.org/LICENSE', 'sha256': digest}]},
                    {'integrity': 'sha512-other', 'component': 'Unrelated', 'license': 'GPL-3.0', 'texts': []}]
        record = npm_notices.package_record(self.root, package, tgz, None, embedded, {'MIT'})
        self.assertEqual(record['issues'], [])
        texts = [item['text'] for item in record['texts']]
        self.assertTrue(texts[0].endswith('MIT terms'))
        self.assertIn('/* Copyright (c) Fork authors */', texts)
        self.assertIn('Embedded MIT terms', texts)

    def test_missing_text_unpermitted_license_and_embedded_review_are_issues(self):
        package = dict(name='odd', **registry('odd', license='SSPL-1.0'))
        tgz = archive(self.root / 'odd.tgz', {'package/index.js': b'module.exports = 1;'})
        embedded = [{'integrity': package['integrity'], 'component': 'Copied', 'license': 'GPL-3.0', 'texts': []}]
        record = npm_notices.package_record(self.root, package, tgz, None, embedded, {'MIT'})
        self.assertTrue(any('no license/notice' in issue for issue in record['issues']))
        self.assertTrue(any("'SSPL-1.0'" in issue for issue in record['issues']))
        self.assertTrue(any('Copied' in issue for issue in record['issues']))
        with self.assertRaisesRegex(ValueError, 'unresolved'):
            npm_notices.render({'platform': 'ios', 'packages': [record], 'issues': record['issues']}, [])

    def test_fallback_text_is_digest_bound_and_cannot_hide_unresolved_attribution(self):
        package = dict(name='bare', **registry('bare'))
        tgz = archive(self.root / 'bare.tgz', {'package/index.js': b''})
        path, digest = self.evidence(b'Recovered license')
        fallback = {'texts': [{'path': path, 'sha256': digest, 'source': 'https://example.org'}], 'unresolved': []}
        record = npm_notices.package_record(self.root, package, tgz, fallback, [], {'MIT'})
        self.assertEqual(record['issues'], [])
        self.assertEqual(record['texts'][0]['text'], 'Recovered license')
        record = npm_notices.package_record(self.root, package, tgz, dict(fallback, unresolved=['author unknown']),
                                            [], {'MIT'})
        self.assertEqual(record['issues'], ['author unknown'])
        (self.root / path).write_bytes(b'Changed')
        with self.assertRaisesRegex(ValueError, 'evidence changed'):
            npm_notices.package_record(self.root, package, tgz, fallback, [], {'MIT'})
        with self.assertRaisesRegex(ValueError, 'escapes'):
            npm_notices._evidence_text(self.root, '../outside.txt', digest)

    def test_unreviewed_mpl_needs_corresponding_source(self):
        package = dict(name='mpl-thing', **registry('mpl-thing', license='MPL-2.0'))
        tgz = archive(self.root / 'mpl.tgz', {'package/LICENSE': b'MPL terms'})
        record = npm_notices.package_record(self.root, package, tgz, None, [], {'MIT', 'MPL-2.0'})
        self.assertFalse(record['mpl'])
        self.assertTrue(any('corresponding source' in issue for issue in record['issues']))

    def test_reviewed_mobile_runtime_archives_keep_their_upstream_notice(self):
        provenance = npm_notices.fallbacks(ROOT)
        for name in ('@ubjs/core', '@ubjs/react-native'):
            key = next(key for key in provenance if key[0] == name)
            package = {'name': name, 'version': key[1], 'integrity': key[2], 'license': 'MPL-2.0',
                       'resolved': f'https://registry.npmjs.org/{name}/-/{name.split("/")[1]}-{key[1]}.tgz'}
            tgz = archive(self.root / f'{name.split("/")[1]}.tgz', {'package/index.js': b''})
            record = npm_notices.package_record(ROOT, package, tgz, provenance[key], [],
                                                npm_notices.allowed_licenses(ROOT))
            self.assertEqual(record['issues'], [], name)
            self.assertTrue(record['mpl'])
            self.assertIn('Mozilla Public', record['texts'][0]['text'])


class ReportTests(ClosureFixture):
    def test_only_allowlisted_packages_are_rendered_per_platform(self):
        (self.root / 'deny.toml').write_text('[licenses]\nallow = ["MIT"]\n')
        evidence = self.root / npm_notices.EVIDENCE
        evidence.mkdir(parents=True)
        (evidence / 'provenance.json').write_text(json.dumps({'schema': 1, 'packages': []}))
        (evidence / 'embedded-sources.json').write_text('[]')
        (self.root / npm_inventory.ALLOWLIST).write_text(npm_inventory.allowlist_document(
            {'android': ['ordinary@1.0.0', 'runtime@1.0.0'], 'ios': ['ordinary@1.0.0', 'unknown@9.9.9']}))

        def fetched(package, cache):
            return archive(self.root / f"{package['name']}.tgz", {'package/LICENSE': package['name'].encode()})
        with mock.patch.object(npm_notices.npm_closure, 'package_archive', side_effect=fetched):
            android = npm_notices.report(self.root, self.root / 'cache', 'android')
            ios = npm_notices.report(self.root, self.root / 'cache', 'ios')
        text = npm_notices.render(android, [])
        self.assertTrue(text.startswith('ordinary 1.0.0 (MIT)\nhttps://registry.npmjs.org/ordinary/'))
        self.assertIn('runtime 1.0.0 (MIT)', text)
        self.assertNotIn('casework', text)
        self.assertEqual(ios['issues'], ['unknown@9.9.9: allowlisted package is not in the locked production closure'])


if __name__ == '__main__':
    unittest.main()
