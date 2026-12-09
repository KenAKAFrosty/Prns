import json
from pathlib import Path
import tempfile
import unittest

import outputs


class OutputOwnershipTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.manifest = self.root / 'outputs.json'
        self.document = {'schemaVersion': 1, 'directories': ['generated'],
                         'files': ['adapter.rs'], 'scaffolding': ['package.json']}
        self.manifest.write_text(json.dumps(self.document))
        self.expected = {self.root / 'generated/api.ts': 'current\n',
                         self.root / 'adapter.rs': 'adapter\n'}
        self.synchronize(check=False)

    def synchronize(self, check):
        outputs.synchronize_outputs(self.expected, check, self.root, self.manifest)

    def test_check_rejects_obsolete_outputs_without_rewriting_any_file(self):
        obsolete = self.root / 'generated/old-api.ts'
        obsolete.write_text('obsolete\n')
        (self.root / 'generated/api.ts').write_text('stale\n')
        before = {file: file.read_bytes() for file in self.root.rglob('*') if file.is_file()}
        with self.assertRaisesRegex(ValueError, r'old-api.ts \(obsolete\)'):
            self.synchronize(check=True)
        self.assertEqual(before, {file: file.read_bytes() for file in before})

    def test_generation_removes_obsolete_owned_output_and_preserves_scaffolding(self):
        obsolete = self.root / 'generated/old-api.ts'
        obsolete.write_text('obsolete\n')
        scaffolding = self.root / 'package.json'
        scaffolding.write_text('owned by application\n')
        (self.root / 'generated/api.ts').write_text('stale\n')
        self.synchronize(check=False)
        self.assertFalse(obsolete.exists())
        self.assertEqual(scaffolding.read_text(), 'owned by application\n')
        self.assertEqual((self.root / 'generated/api.ts').read_text(), 'current\n')
        self.synchronize(check=True)

    def test_unowned_output_is_rejected_before_deleting_obsolete_files(self):
        obsolete = self.root / 'generated/old-api.ts'
        obsolete.write_text('obsolete\n')
        self.expected[self.root / 'package.json'] = 'would overwrite scaffolding\n'
        with self.assertRaisesRegex(ValueError, 'unowned path'):
            self.synchronize(check=False)
        self.assertTrue(obsolete.exists())
        self.assertFalse((self.root / 'package.json').exists())

    def test_symlink_in_owned_directory_never_deletes_or_overwrites_its_target(self):
        outside = self.root / 'handwritten.txt'
        outside.write_text('keep\n')
        (self.root / 'generated/old-api.ts').symlink_to(outside)
        with self.assertRaisesRegex(ValueError, 'symlink'):
            self.synchronize(check=False)
        self.assertEqual(outside.read_text(), 'keep\n')

    def test_manifest_rejects_path_escape_and_symlinked_directory(self):
        for invalid in ('../outside', '/absolute', '.', 'generated/../outside'):
            with self.subTest(path=invalid):
                self.document['directories'] = [invalid]
                self.manifest.write_text(json.dumps(self.document))
                with self.assertRaisesRegex(ValueError, 'invalid generated-output path'):
                    self.synchronize(check=False)
        (self.root / 'linked').symlink_to(self.root / 'generated', target_is_directory=True)
        self.document['directories'] = ['linked']
        self.manifest.write_text(json.dumps(self.document))
        with self.assertRaisesRegex(ValueError, 'symlink'):
            self.synchronize(check=False)

    def test_incomplete_generator_result_cannot_erase_a_directory(self):
        self.expected.pop(self.root / 'generated/api.ts')
        with self.assertRaisesRegex(ValueError, 'omitted an owned output directory'):
            self.synchronize(check=False)
        self.assertEqual((self.root / 'generated/api.ts').read_text(), 'current\n')


if __name__ == '__main__':
    unittest.main()
