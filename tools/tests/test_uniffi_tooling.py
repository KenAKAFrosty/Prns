from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from collections.abc import Mapping
from pathlib import Path
from types import ModuleType
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
UNIFFI = ROOT / "tools" / "uniffi"


def load(name: str, path: Path) -> ModuleType:
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


tooling = load("uniffi_tooling", UNIFFI / "tooling.py")
with mock.patch.dict(sys.modules, {"tooling": tooling}):
    check = load("uniffi_identity_swift_check", UNIFFI / "check-identity-swift.py")

BINDGEN_VERSION = "uniffi-bindgen 0.31.2"
KOTLIN_CHECKSUM_SOURCE = """// Other generated code stays unchanged.
internal object IntegrityCheckingUniffiLib {
    external fun uniffi_example_checksum_func_example(
    ): Int
}
private fun uniffiCheckApiChecksums(lib: IntegrityCheckingUniffiLib) {
    if (lib.uniffi_example_checksum_func_example() != 34967) {
        throw RuntimeException("UniFFI API checksum mismatch: try cleaning and rebuilding your project")
    }
}
// Contract checks and domain methods stay unchanged.
"""
KOTLIN_CHECKSUM_CORRECTED = KOTLIN_CHECKSUM_SOURCE.replace(
    "lib.uniffi_example_checksum_func_example()",
    "lib.uniffi_example_checksum_func_example().toUShort().toInt()",
)


class KotlinChecksumTests(unittest.TestCase):
    def test_narrows_each_comparison_and_keeps_everything_else(self) -> None:
        self.assertEqual(
            tooling.normalize_kotlin_checksums(KOTLIN_CHECKSUM_SOURCE, BINDGEN_VERSION),
            KOTLIN_CHECKSUM_CORRECTED,
        )

    def test_namespace_without_checksums_keeps_its_empty_function(self) -> None:
        source = "private fun uniffiCheckApiChecksums(lib: IntegrityCheckingUniffiLib) {\n}\n"
        self.assertEqual(tooling.normalize_kotlin_checksums(source, BINDGEN_VERSION), source)

    def test_other_generator_versions_are_rejected(self) -> None:
        for version in ("uniffi-bindgen 0.31.1", "uniffi-bindgen 0.32.1", ""):
            with self.subTest(version=version), self.assertRaisesRegex(ValueError, "version"):
                tooling.normalize_kotlin_checksums(KOTLIN_CHECKSUM_SOURCE, version)

    def test_missing_disabled_or_changed_checks_are_rejected(self) -> None:
        for source in (
            "",
            KOTLIN_CHECKSUM_SOURCE + KOTLIN_CHECKSUM_SOURCE,
            KOTLIN_CHECKSUM_SOURCE.replace("): Int", "): Short"),
            KOTLIN_CHECKSUM_SOURCE.replace("34967", "65536"),
            KOTLIN_CHECKSUM_SOURCE.replace("34967", "-1"),
            KOTLIN_CHECKSUM_SOURCE.replace("!=", "=="),
            KOTLIN_CHECKSUM_SOURCE.replace("throw RuntimeException", "println"),
            KOTLIN_CHECKSUM_SOURCE.replace("    external fun", "    // external fun"),
            KOTLIN_CHECKSUM_SOURCE.replace("    if (", "    // if ("),
            KOTLIN_CHECKSUM_CORRECTED,
        ):
            with self.subTest(source=source), self.assertRaises(ValueError):
                tooling.normalize_kotlin_checksums(source, BINDGEN_VERSION)

    def test_empty_function_cannot_hide_a_non_int_declaration(self) -> None:
        source = (
            "    external fun uniffi_example_checksum_func_example(\n    ): Short\n"
            "private fun uniffiCheckApiChecksums(lib: IntegrityCheckingUniffiLib) {\n}\n"
        )
        with self.assertRaisesRegex(ValueError, "template"):
            tooling.normalize_kotlin_checksums(source, BINDGEN_VERSION)

    def test_extra_declaration_cannot_omit_its_comparison(self) -> None:
        source = KOTLIN_CHECKSUM_SOURCE.replace(
            "internal object IntegrityCheckingUniffiLib {",
            "internal object IntegrityCheckingUniffiLib {\n"
            "    external fun uniffi_example_checksum_func_other(\n    ): Int",
        )
        with self.assertRaisesRegex(ValueError, "template"):
            tooling.normalize_kotlin_checksums(source, BINDGEN_VERSION)


class GenerationTests(unittest.TestCase):
    def recipe(self, root: Path, outputs: Mapping[object, Path]) -> object:
        return tooling.BindingRecipe(
            manifest=root / "image" / "Cargo.toml",
            package="example-image",
            library_name="example_image",
            outputs=outputs,
            features=("uniffi-bindgen", "extra"),
        )

    def fake_generator(self, calls: list[tuple[object, ...]]) -> object:
        def generate(*args: object, cwd: Path | None = None, env: object = None) -> None:
            calls.append(args)
            if args[:2] == ("cargo", "build"):
                return
            destination = Path(str(args[args.index("--out-dir") + 1]))
            languages = [args[index + 1] for index, arg in enumerate(args) if arg == "--language"]
            destination.mkdir()
            if "swift" in languages:
                (destination / "Example.swift").write_text("swift  \n")
                (destination / "ExampleFFI.h").write_text("header\n")
                (destination / "ExampleFFI.modulemap").write_text("module\n")
                (destination / "notes.txt").write_text("ignored\n")
            if "kotlin" in languages:
                (destination / "example").mkdir()
                (destination / "example" / "example.kt").write_text(KOTLIN_CHECKSUM_SOURCE)

        return generate

    def test_recipe_builds_its_image_and_returns_every_selected_language(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            target = root / "target"
            target.mkdir()
            swift, kotlin = root / "out" / "swift", root / "out" / "kotlin"
            recipe = self.recipe(root, {tooling.Language.SWIFT: swift, tooling.Language.KOTLIN: kotlin})
            calls: list[tuple[object, ...]] = []
            with mock.patch.object(tooling, "run", side_effect=self.fake_generator(calls)), \
                    mock.patch.object(tooling, "capture", return_value=BINDGEN_VERSION + "\n") as version:
                files = tooling.generated_files(recipe, {"CARGO_TARGET_DIR": str(target)})
            build, generate = calls
            self.assertEqual(build, (
                "cargo", "build", "--locked", "--manifest-path", recipe.manifest,
                "-p", "example-image", "--lib", "--bin", "uniffi-bindgen",
                "--features", "uniffi-bindgen,extra",
            ))
            library, bindgen = tooling.native_artifacts(target, recipe)
            self.assertEqual(version.call_args.args, (bindgen, "--version"))
            self.assertEqual(generate[:4], (bindgen, "generate", "--library", library))
            self.assertEqual(generate[4:8], ("--language", "swift", "--language", "kotlin"))
            self.assertEqual(files, {
                swift / "Example.swift": "swift\n",
                swift / "ExampleFFI.h": "header\n",
                swift / "ExampleFFI.modulemap": "module\n",
                kotlin / "example" / "example.kt": KOTLIN_CHECKSUM_CORRECTED,
            })
            self.assertFalse((root / "out").exists())

    def test_swift_only_recipe_skips_the_kotlin_version_gate(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            target = root / "target"
            target.mkdir()
            swift = root / "swift"
            calls: list[tuple[object, ...]] = []
            with mock.patch.object(tooling, "run", side_effect=self.fake_generator(calls)), \
                    mock.patch.object(tooling, "capture") as version:
                files = tooling.generated_files(
                    self.recipe(root, {tooling.Language.SWIFT: swift}), {"CARGO_TARGET_DIR": str(target)}
                )
            version.assert_not_called()
            self.assertEqual(set(files), {swift / "Example.swift", swift / "ExampleFFI.h", swift / "ExampleFFI.modulemap"})

    def test_unreviewed_bindgen_version_fails_before_generation(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            calls: list[tuple[object, ...]] = []
            with mock.patch.object(tooling, "run", side_effect=self.fake_generator(calls)), \
                    mock.patch.object(tooling, "capture", return_value="uniffi-bindgen 0.32.1\n"), \
                    self.assertRaisesRegex(ValueError, "0.31.2"):
                tooling.generated_files(
                    self.recipe(root, {tooling.Language.KOTLIN: root / "kotlin"}), {"CARGO_TARGET_DIR": str(root)}
                )
            self.assertEqual([call[:2] for call in calls], [("cargo", "build")])

    def test_empty_language_selection_fails_before_building(self) -> None:
        with mock.patch.object(tooling, "run") as command, \
                self.assertRaisesRegex(ValueError, "at least one output language"):
            tooling.generated_files(self.recipe(Path("/example"), {}), {})
        command.assert_not_called()


class SwiftConsumerTests(unittest.TestCase):
    def test_image_and_module_are_linked_without_running_the_consumer(self) -> None:
        root = Path("/example")
        env = {"CARGO_TARGET_DIR": str(root / "target")}
        with mock.patch.object(tooling, "run") as command:
            executable = tooling.compile_swift_consumer(
                generated_sources=(root / "generated" / "Telemetry.swift",),
                module_maps=(root / "headers" / "TelemetryFFI.modulemap",),
                module_name="Telemetry",
                native_library=root / "native" / "libtelemetry.dylib",
                fixture=root / "tests" / "consumer.swift",
                output_dir=root / "build",
                env=env,
            )
        self.assertEqual(executable, root / "build" / "swift-conformance")
        module, consumer = command.call_args_list
        self.assertIn(root / "native" / "libtelemetry.dylib", module.args)
        self.assertIn(root / "native", module.args)
        self.assertIn(root / "generated" / "Telemetry.swift", module.args)
        self.assertIn(root / "build" / "libTelemetry.dylib", consumer.args)
        self.assertIn(root / "tests" / "consumer.swift", consumer.args)
        for call in (module, consumer):
            self.assertEqual(call.args[:2], ("xcrun", "swiftc"))
            self.assertEqual(
                call.args[call.args.index("-module-cache-path") + 1], root / "target" / "swift-module-cache"
            )
            self.assertIn("-fmodule-map-file=/example/headers/TelemetryFFI.modulemap", call.args)
            self.assertEqual(call.kwargs, {"cwd": root / "build", "env": env})

    def test_multiple_namespaces_share_one_module(self) -> None:
        root = Path("/example")
        sources = (root / "a" / "First.swift", root / "b" / "Second.swift")
        maps = (root / "a" / "FirstFFI.modulemap", root / "b" / "SecondFFI.modulemap")
        with mock.patch.object(tooling, "run") as command:
            tooling.compile_swift_consumer(
                generated_sources=sources,
                module_maps=maps,
                module_name="Together",
                native_library=root / "native" / "libimage.dylib",
                fixture=root / "consumer.swift",
                output_dir=root / "build",
                env={},
            )
        module, consumer = command.call_args_list
        for source in sources:
            self.assertIn(source, module.args)
        for call in (module, consumer):
            self.assertEqual(
                call.args[call.args.index("-module-cache-path") + 1], root / "build" / "swift-module-cache"
            )
            for path in maps:
                self.assertIn(f"-fmodule-map-file={path}", call.args)
                self.assertIn(path.parent, call.args)
        self.assertIn(root / "build" / "libTogether.dylib", consumer.args)

    def test_empty_inputs_fail_before_invoking_the_compiler(self) -> None:
        for sources, maps in (((), (Path("/A.modulemap"),)), ((Path("/A.swift"),), ())):
            with mock.patch.object(tooling, "run") as command, self.assertRaises(ValueError):
                tooling.compile_swift_consumer(
                    generated_sources=sources,
                    module_maps=maps,
                    module_name="Empty",
                    native_library=Path("/lib.dylib"),
                    fixture=Path("/test.swift"),
                    output_dir=Path("/output"),
                    env={},
                )
            command.assert_not_called()


def metadata(reachable: Mapping[str, set[str]], unreachable: Mapping[str, set[str]]) -> str:
    image = f"{check.IMAGE_PACKAGE} 0.1.0"
    packages = {check.IMAGE_PACKAGE: set(), **reachable, **unreachable}
    return json.dumps({
        "packages": [{"id": f"{name} 0.1.0", "name": name} for name in packages],
        "resolve": {"nodes": [
            {"id": image, "deps": [{"pkg": f"{name} 0.1.0"} for name in reachable], "features": []},
            *(
                {"id": f"{name} 0.1.0", "deps": [], "features": sorted(features)}
                for name, features in {**reachable, **unreachable}.items()
            ),
        ]},
    })


class IdentitySwiftCheckTests(unittest.TestCase):
    def test_flags_select_image_features_and_module(self) -> None:
        self.assertEqual(check.parse_profile([]), check.Profile(catalog=False, contact_card=False))
        catalog_card = check.parse_profile(["--catalog", "--contact-card"])
        self.assertEqual(catalog_card, check.Profile(catalog=True, contact_card=True))
        self.assertEqual(catalog_card.features(), ("catalog", "contact-card"))
        self.assertEqual(check.Profile(catalog=False, contact_card=False).module_name(), "PrnsIdentityKeys")
        self.assertEqual(catalog_card.module_name(), "PrnsIdentityCatalog")

    def test_each_optional_feature_only_adds_exports(self) -> None:
        keys = check.expected_exports(check.Profile(catalog=False, contact_card=False))
        key_card = check.expected_exports(check.Profile(catalog=False, contact_card=True))
        catalog = check.expected_exports(check.Profile(catalog=True, contact_card=False))
        catalog_card = check.expected_exports(check.Profile(catalog=True, contact_card=True))
        self.assertTrue(keys < key_card < catalog_card)
        self.assertTrue(keys < catalog < catalog_card)
        self.assertEqual(catalog_card, key_card | catalog | {
            "uniffi_prns_identities_fn_method_identityclient_contact_card"
        })

    def test_export_check_reports_missing_and_extra_symbols(self) -> None:
        profile = check.Profile(catalog=False, contact_card=False)
        header = "\n".join(f"void {name}(void);" for name in sorted(check.expected_exports(profile)))
        check.check_exports(header, profile)
        with self.assertRaisesRegex(ValueError, "missing=.*keyowner_lease.*extra=.*uniffi_x_fn_func_new"):
            check.check_exports(
                header.replace("method_keyowner_lease", "method_keyowner_renamed")
                + "\nvoid uniffi_x_fn_func_new(void);",
                profile,
            )

    def test_dependency_check_follows_only_the_image_graph(self) -> None:
        native = {"prns-identities": set()}
        card = {"prns-contact-card": set()}
        accepted = (
            (check.Profile(catalog=False, contact_card=False), native, {"tokio": {"rt"}}),
            (check.Profile(catalog=False, contact_card=True), {**native, **card}, {}),
            (check.Profile(catalog=True, contact_card=False), {"prns-identities": {"owner"}, "tokio": {"sync"}}, {}),
        )
        for profile, reachable, unreachable in accepted:
            with self.subTest(profile=profile), \
                    mock.patch.object(check.tooling, "capture", return_value=metadata(reachable, unreachable)) as cargo:
                check.check_dependencies({}, profile)
            command = cargo.call_args.args
            self.assertEqual(command[:2], ("cargo", "metadata"))
            if profile.features():
                self.assertEqual(command[-2:], ("--features", ",".join(profile.features())))
            else:
                self.assertNotIn("--features", command)

    def test_dependency_check_rejects_profile_violations(self) -> None:
        rejected = (
            (check.Profile(catalog=False, contact_card=False), {"prns-identities": set(), "tokio": {"sync"}}, "tokio"),
            (check.Profile(catalog=False, contact_card=False), {"prns-identities": {"owner"}}, "catalog features"),
            (check.Profile(catalog=False, contact_card=True), {"prns-identities": set()}, "contact-card"),
            (check.Profile(catalog=False, contact_card=False), {"prns-contact-card": set()}, "contact-card"),
            (check.Profile(catalog=True, contact_card=False), {"tokio": {"sync", "rt"}}, "beyond sync"),
        )
        for profile, reachable, message in rejected:
            with self.subTest(profile=profile, reachable=reachable), \
                    mock.patch.object(check.tooling, "capture", return_value=metadata(reachable, {})), \
                    self.assertRaisesRegex(ValueError, message):
                check.check_dependencies({}, profile)


if __name__ == "__main__":
    unittest.main()
