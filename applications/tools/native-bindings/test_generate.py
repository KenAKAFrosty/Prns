"""The assembly adds entry points only; it never lists or edits domain methods."""
import unittest
from unittest.mock import patch

import generate


class Assembly(unittest.TestCase):
    def sources(self):
        ts = generate.BINDINGS / 'typescript'
        return {
            ts / 'prns_chat_app.ts': 'export function appApiVersion() { return 1; }\n',
            ts / 'prns_chat_app-ffi.ts': 'app ABI checksums\n',
            ts / 'prns_host_uniffi.ts': 'host implementation\n',
            ts / 'prns_host_uniffi-ffi.ts': 'host ABI checksums\n',
            ts / 'prns_new_domain.ts': 'a later domain; its methods stay here\n',
            ts / 'prns_new_domain-ffi.ts': 'later ABI checksums\n',
        }

    def test_a_new_namespace_is_kept_and_initialized_without_naming_its_methods(self):
        sources = self.sources()
        result = generate.assemble(sources, 7)
        for path, content in sources.items():
            if path.name not in {'prns_host_uniffi.ts', 'prns_host_uniffi-ffi.ts'}:
                self.assertEqual(result[path], content)
        index = result[generate.BINDINGS / 'index.ts']
        native = result[generate.BINDINGS / 'index.native.ts']
        self.assertIn('export * as prns_new_domain', index)
        self.assertIn('prns_new_domain.initialize();', native)
        self.assertIn('appApiVersion() !== 7', native)
        self.assertNotIn('prns_host_uniffi.initialize()', native)
        host = generate.BINDINGS / 'typescript/prns_host_uniffi.ts'
        self.assertIn('from "personal-rns-expo/bindings"', result[host])
        self.assertNotIn(host.with_name('prns_host_uniffi-ffi.ts'), result)

    def test_the_native_entry_point_does_not_import_itself_through_metro(self):
        result = generate.assemble(self.sources(), 1)
        index = result[generate.BINDINGS / 'index.ts']
        native = result[generate.BINDINGS / 'index.native.ts']
        exports = [line for line in index.splitlines() if line.startswith('export ')]
        self.assertEqual(exports, [line for line in native.splitlines() if line.startswith('export ')])
        self.assertTrue(all('from "./typescript/' in line for line in exports))
        self.assertNotIn('from "./index"', native)

    def test_the_generator_barrel_cannot_initialize_the_sdk_host_again(self):
        sources = self.sources()
        barrel = generate.BINDINGS / 'typescript/index.ts'
        sources[barrel] = 'prns_host_uniffi.default.initialize();\n'
        result = generate.assemble(sources, 1)
        self.assertEqual(result, generate.assemble(self.sources(), 1))
        self.assertNotIn(barrel, result)

    def test_a_missing_host_namespace_fails(self):
        sources = self.sources()
        del sources[generate.BINDINGS / 'typescript/prns_host_uniffi.ts']
        with self.assertRaisesRegex(ValueError, 'host namespace'):
            generate.assemble(sources, 1)

    def test_the_api_version_comes_from_the_crate(self):
        source = (generate.CRATE / 'src/lib.rs').read_text()
        self.assertIn(f'pub const APP_API_VERSION: u32 = {generate.app_api_version()};', source)

    def test_a_check_compares_the_bindings_and_stages_nothing(self):
        provider = generate.sdk.image_provider(generate.IMAGE)
        with patch.object(generate, 'generated_files', return_value={}), \
                patch.object(generate.outputs, 'existing_outputs'), \
                patch.object(generate.outputs, 'synchronize_outputs') as bindings, \
                patch.object(generate.sdk, 'generate') as staged, \
                patch.object(generate, 'compile_package') as compiled:
            generate.generate('cli', {}, check=True)
        self.assertTrue(bindings.call_args.args[1])
        staged.assert_not_called()
        compiled.assert_not_called()
        with patch.object(generate, 'generated_files', return_value={}), \
                patch.object(generate.outputs, 'existing_outputs'), \
                patch.object(generate.outputs, 'synchronize_outputs'), \
                patch.object(generate.sdk, 'selected_destination', return_value=generate.SDK_PACKAGE), \
                patch.object(generate.sdk, 'generate') as staged, \
                patch.object(generate, 'compile_package') as compiled:
            generate.generate('cli', {}, native=True)
        self.assertEqual(staged.call_args.args[0]['libraryName'], provider['libraryName'])
        self.assertEqual(staged.call_args.args[3:], (False, generate.SDK_PACKAGE, True))
        compiled.assert_called_once_with(generate.SDK_PACKAGE)

    def test_the_bindings_and_the_sdk_use_one_provider(self):
        provider = generate.sdk.image_provider(generate.IMAGE)
        recipe = generate.recipe(provider)
        self.assertEqual(recipe.manifest, generate.CRATE / 'Cargo.toml')
        self.assertEqual(recipe.package, 'prns-chat-app')
        self.assertEqual(recipe.library_name, 'prns_chat_app')
        self.assertEqual(recipe.features, ('uniffi-bindgen',))


if __name__ == '__main__':
    unittest.main()
