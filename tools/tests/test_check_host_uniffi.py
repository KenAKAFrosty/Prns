import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location('host_uniffi_check', ROOT / 'tools/repo/check-host-uniffi.py')
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)
sys.path.insert(0, str(ROOT / 'tools/uniffi'))
import tooling


def metadata():
    names = ['prns-host-uniffi-image', 'prns-host-uniffi', 'prns-host-runtime']
    return {
        'packages': [{'id': name, 'name': name, 'manifest_path': '/repo/' + name + '/Cargo.toml'}
                     for name in names],
        'resolve': {'nodes': [
            {'id': name, 'features': [],
             'deps': [{'pkg': names[index + 1]}] if index + 1 < len(names) else []}
            for index, name in enumerate(names)]},
    }


def add_dependency(document, name, *, selected=True, manifest=None):
    document['packages'].append({'id': name, 'name': name,
                                'manifest_path': manifest or '/repo/' + name + '/Cargo.toml'})
    document['resolve']['nodes'].append({'id': name, 'features': [], 'deps': []})
    if selected:
        document['resolve']['nodes'][0]['deps'].append({'pkg': name})


class StandaloneHostCheckerTests(unittest.TestCase):
    def check_metadata(self, document):
        with patch.object(tooling, 'capture', return_value=json.dumps(document)) as capture:
            CHECK.check_dependencies({'TEST': 'retained'})
        return capture.call_args

    def test_shipping_profile_is_resolved_without_generator(self):
        command = self.check_metadata(metadata()).args
        self.assertIn('--locked', command)
        self.assertIn('--filter-platform', command)
        self.assertIn(CHECK.IMAGE / 'Cargo.toml', command)
        self.assertNotIn('--features', command)
        self.assertNotIn('uniffi-bindgen', command)
        self.assertNotIn('--all-features', command)

    def test_only_selected_dependency_closure_is_evaluated(self):
        document = metadata()
        add_dependency(document, 'prns-identities', selected=False)
        self.check_metadata(document)
        document['resolve']['nodes'][0]['deps'].append({'pkg': 'prns-identities'})
        with self.assertRaisesRegex(ValueError, 'prns-identities'):
            self.check_metadata(document)

    def test_unrelated_domain_and_generation_dependencies_fail_closed(self):
        for name in ('prns-service-runtime', 'prns-service-runtime-uniffi-image', 'prns-groups',
                     'prns-identities-core', 'prns-lxmf-service', 'prns-contact-card',
                     'uniffi_bindgen', 'uniffi_bindgen_react_native'):
            with self.subTest(package=name):
                document = metadata()
                add_dependency(document, name)
                with self.assertRaisesRegex(ValueError, name):
                    self.check_metadata(document)
        document = metadata()
        add_dependency(document, 'product', manifest='/repo/applications/product/Cargo.toml')
        with self.assertRaisesRegex(ValueError, 'application code'):
            self.check_metadata(document)

    def test_missing_host_crate_or_storage_is_rejected(self):
        document = metadata()
        document['resolve']['nodes'][1]['deps'] = []
        with self.assertRaisesRegex(ValueError, 'prns-host-runtime'):
            self.check_metadata(document)
        for name in ('prns-storage', 'redb'):
            with self.subTest(package=name):
                document = metadata()
                add_dependency(document, name)
                with self.assertRaisesRegex(ValueError, name):
                    self.check_metadata(document)

    def test_swift_cli_checks_contract_and_transport_before_qualifying(self):
        with tempfile.TemporaryDirectory() as directory:
            with patch.object(CHECK.sys, 'platform', 'darwin'), \
                    patch.dict(os.environ, {'CARGO_TARGET_DIR': directory}), \
                    patch.object(CHECK, 'run') as run, \
                    patch.object(CHECK, 'qualify_swift') as qualify:
                CHECK.main(['--language', 'swift'])
            qualify.assert_called_once_with(Path(directory))
            commands = [call.args for call in run.call_args_list]
            self.assertEqual(len(commands), 2)
            self.assertIn('--check', commands[0])
            self.assertEqual(commands[1][-2:], ('--test', 'transport'))

    def test_recipe_checks_shipping_before_enabling_bindgen(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory)
            events = []
            def check(env):
                events.append('shipping')
            def generate(recipe, env):
                events.append(('generation', recipe.features))
                self.assertEqual(recipe.manifest, CHECK.IMAGE / 'Cargo.toml')
                self.assertEqual(list(recipe.outputs), [tooling.Language.SWIFT])
                return {}
            with patch.object(tooling, 'environment', return_value={}), \
                    patch.object(CHECK, 'check_dependencies', side_effect=check), \
                    patch.object(tooling, 'generated_files', side_effect=generate), \
                    patch.object(tooling, 'compile_swift_consumer', return_value=target / 'consumer') as compile, \
                    patch.object(CHECK, 'run') as execute:
                CHECK.qualify_swift(target)
            self.assertEqual(events, ['shipping', ('generation', ('uniffi-bindgen',))])
            self.assertEqual(compile.call_args.kwargs['module_name'], 'PrnsHostBindings')
            self.assertEqual(compile.call_args.kwargs['native_library'],
                             target / 'debug/libprns_host_mobile.dylib')
            self.assertEqual(compile.call_args.kwargs['fixture'],
                             CHECK.IMAGE.parent / 'tests/swift_conformance.swift')
            self.assertEqual(execute.call_args.args[0], target / 'consumer')


if __name__ == '__main__':
    unittest.main()
