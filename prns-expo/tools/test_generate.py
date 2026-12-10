import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace

spec = importlib.util.spec_from_file_location('sdk_generation', Path(__file__).with_name('generate.py'))
generate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(generate)


class ImageProviderTests(unittest.TestCase):
    def test_default_provider_selects_the_sdk_image_crate(self):
        provider = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        self.assertEqual(
            {key: provider[key] for key in ('id', 'package', 'libraryName', 'crateDirectory', 'manifest')},
            {'id': 'default', 'package': 'prns-expo-image', 'libraryName': 'prns_host_mobile',
             'crateDirectory': generate.PACKAGE / 'image',
             'manifest': generate.PACKAGE / 'image/Cargo.toml'})

    def test_rejects_provider_lists_and_unknown_fields(self):
        provider = json.loads((generate.PACKAGE / 'providers/default.json').read_text())
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'provider.json'
            (Path(temporary) / 'image').mkdir()
            (Path(temporary) / 'image/Cargo.toml').write_text('')
            provider['crateDirectory'] = 'image'
            for document in ({'schemaVersion': 1, 'providers': [provider]},
                             dict(provider, manifest='image/Cargo.toml')):
                path.write_text(json.dumps(document))
                with self.assertRaisesRegex(ValueError, 'unknown image provider fields'):
                    generate.image_provider(path)
            path.write_text(json.dumps(dict(provider, crateDirectory='missing')))
            with self.assertRaisesRegex(ValueError, 'has no Cargo.toml'):
                generate.image_provider(path)

    def test_platform_selections_agree_and_have_no_source_paths(self):
        provider = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        for path, content in generate.selection_files(provider).items():
            self.assertIn('prns_host_mobile', content)
            self.assertNotIn(str(generate.ROOT), content)
            self.assertTrue(path.is_relative_to(generate.PACKAGE))

    def test_generator_features_do_not_enter_native_image_builds(self):
        default = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        providers = [default, dict(default, id='aggregate', features=['host-test'])]
        for provider in providers:
            with self.subTest(provider=provider['id']), tempfile.TemporaryDirectory() as temporary:
                destination = Path(temporary).resolve()
                with patch.object(generate.react_native, 'typescript_files', return_value={}) as generated, \
                        patch.object(generate.outputs, 'synchronize_outputs'), \
                        patch.object(generate.package_staging, 'synchronize'):
                    generate.generate(provider, 'generator', {}, True, destination)
                recipe = generated.call_args.args[1]
                self.assertIn('uniffi-bindgen', recipe.features)
                self.assertNotIn('uniffi-bindgen', provider['features'])
                configs = []

                def capture_config(cli, env, args, config):
                    configs.append(config.read_text())

                with patch.object(generate.react_native, 'build_mobile', side_effect=capture_config):
                    generate.build(provider, 'generator', {}, SimpleNamespace(), destination)
                self.assertEqual(len(configs), 1)
                self.assertNotIn('uniffi-bindgen', configs[0])

    def test_rejects_invalid_generation_features(self):
        provider = json.loads((generate.PACKAGE / 'providers/default.json').read_text())
        provider['crateDirectory'] = str(generate.PACKAGE / 'image')
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'provider.json'
            for invalid in ('uniffi-bindgen', [False]):
                provider['generationFeatures'] = invalid
                path.write_text(json.dumps(provider))
                with self.assertRaisesRegex(ValueError, 'generationFeatures must be a list of strings'):
                    generate.image_provider(path)

    def test_aggregate_cannot_replace_default_tracked_sdk(self):
        default = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        for provider in (dict(default, id='aggregate'), dict(default, libraryName='aggregate_image')):
            with self.subTest(provider=provider), \
                    patch.object(generate.react_native, 'typescript_files') as generated:
                with self.assertRaisesRegex(ValueError, 'separate --destination'):
                    generate.generate(provider, 'generator', {}, False)
            generated.assert_not_called()

    def test_destination_owns_generated_namespace_and_mobile_build(self):
        provider = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        with tempfile.TemporaryDirectory() as temporary:
            destination = Path(temporary).resolve()
            with patch.object(generate.react_native, 'typescript_files', return_value={}), \
                    patch.object(generate.outputs, 'synchronize_outputs') as synchronize:
                generate.generate(provider, 'generator', {}, False, destination)
            files, check, root, _ = synchronize.call_args.args
            self.assertEqual(root, destination)
            self.assertTrue(all(path.is_relative_to(destination) for path in files))
            self.assertIn(destination / 'src/generated/contract.generated.ts', files)
            configs = []
            with patch.object(generate.react_native, 'build_mobile', side_effect=lambda _cli, _env, _args, config: configs.append(config)):
                generate.build(provider, 'generator', {}, SimpleNamespace(), destination)
            self.assertEqual(configs[0].parent, destination)

    def test_destination_cannot_reuse_binaries_from_another_image(self):
        provider = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        with tempfile.TemporaryDirectory() as temporary:
            destination = Path(temporary).resolve()
            generate.package_staging.synchronize(generate.PACKAGE, destination, False)
            (destination / 'native-image.json').write_text(json.dumps({'libraryName': 'another_image'}))
            with self.assertRaisesRegex(ValueError, 'another image'):
                generate.selected_destination(provider, destination)


class AggregateNativeOwnershipTests(unittest.TestCase):
    def test_all_native_namespaces_share_selected_package_but_ts_host_is_single(self):
        default = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        provider = dict(default, id='aggregate', libraryName='aggregate_image')
        with tempfile.TemporaryDirectory() as temporary:
            destination = Path(temporary).resolve()
            sources = {
                destination / 'src/generated/prns_host_uniffi.ts': 'canonical host converter\n',
                destination / 'src/generated/prns_host_uniffi-ffi.ts': 'host ABI\n',
                destination / 'src/generated/another_domain.ts': 'domain client\n',
                destination / 'src/generated/another_domain-ffi.ts': 'domain ABI\n',
                destination / 'ios/generated/Host.swift': 'host Swift\n',
                destination / 'ios/generated/Other.swift': 'other Swift using Host\n',
                destination / 'ios/generated/OtherFFI.h': 'other C ABI\n',
                destination / 'ios/generated/OtherFFI.modulemap': 'other C module\n',
                destination / 'android/generated/owning/other.kt': 'other Kotlin package\n',
            }
            (destination / generate.package_staging.MARKER).write_text(
                json.dumps({'schemaVersion': 1, 'files': []}))
            stale = destination / 'android/generated/removed/old.kt'
            stale.parent.mkdir(parents=True)
            stale.write_text('binding of a previous image\n')
            typescript = {path: text for path, text in sources.items() if path.suffix == '.ts'}
            native_sources = {path: text for path, text in sources.items() if path.suffix != '.ts'}
            with patch.object(generate.react_native, 'typescript_files', return_value=typescript), \
                    patch.object(generate.tooling, 'generated_files', return_value=native_sources), \
                    patch.object(generate.outputs, 'synchronize_outputs') as synchronize, \
                    patch.object(generate.package_staging, 'synchronize'):
                generate.generate(provider, 'generator', {}, False, destination, native=True)
            files = synchronize.call_args.args[0]
            self.assertEqual({path: text for path, text in files.items() if path.suffix == '.ts'
                              and path.name != 'contract.generated.ts'
                              and path.name != 'native-image.generated.ts'},
                             {path: text for path, text in sources.items()
                              if path.name in {'prns_host_uniffi.ts', 'prns_host_uniffi-ffi.ts'}})
            native = {path: path.read_text() for directory in ('ios/generated', 'android/generated')
                      for path in (destination / directory).rglob('*') if path.is_file()}
            self.assertEqual(native, {path: text for path, text in sources.items() if path.suffix != '.ts'})
            self.assertFalse(any(path in files for path in native))
            self.assertEqual(json.loads(files[destination / 'native-image.json'])['libraryName'],
                             'aggregate_image')

    def test_source_generation_and_its_check_leave_native_bindings_to_native_builds(self):
        provider = generate.image_provider(generate.PACKAGE / 'providers/default.json')
        with tempfile.TemporaryDirectory() as temporary:
            destination = Path(temporary).resolve()
            for check in (False, True):
                with self.subTest(check=check), \
                        patch.object(generate.react_native, 'typescript_files', return_value={}) as generated, \
                        patch.object(generate.tooling, 'generated_files') as native, \
                        patch.object(generate.outputs, 'synchronize_outputs'), \
                        patch.object(generate.package_staging, 'synchronize'):
                    generate.generate(provider, 'generator', {}, check, destination)
                    recipe = generated.call_args.args[1]
                    self.assertEqual(recipe.outputs, {})
                    native.assert_not_called()
            self.assertFalse((destination / 'ios/generated').exists())
            self.assertFalse((destination / 'android/generated').exists())
