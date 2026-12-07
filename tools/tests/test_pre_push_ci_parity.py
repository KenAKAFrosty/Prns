from __future__ import annotations

import importlib.util
import io
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = ROOT / "validation" / "hygiene" / "pre-push-ci-parity.py"
sys.path.insert(0, str(SCRIPT_PATH.parent))
SPEC = importlib.util.spec_from_file_location("pre_push_ci_parity", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
parity = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = parity
SPEC.loader.exec_module(parity)


class PrePushCiParityTests(unittest.TestCase):
    def gate_names(self, paths: set[str]) -> set[str]:
        return {gate.name for gate in parity.plan_for_paths(paths).gates}

    def library_suites(self, paths: set[str], system: str, gate: str) -> set[str]:
        with mock.patch.object(parity.host_platform, "system", return_value=system):
            gates = parity.plan_for_paths(paths).gates
        selected = [candidate for candidate in gates if candidate.name == gate]
        if not selected:
            return set()
        return set(selected[0].command[4::2])

    def standalone_suites(self, paths: set[str], system: str) -> set[str]:
        return self.library_suites(paths, system, "standalone library suites")

    def group_suites(self, paths: set[str], system: str) -> set[str]:
        return self.library_suites(paths, system, "group library suites")

    def sdk_suites(self, paths: set[str], system: str) -> set[str]:
        return self.library_suites(paths, system, "Expo SDK native images") | self.library_suites(
            paths, system, "Expo SDK suites"
        )

    def service_suites(self, paths: set[str], system: str) -> set[str]:
        return self.library_suites(paths, system, "service runtime suites")

    def test_contact_card_change_selects_its_suites_and_its_dependents(self) -> None:
        contact_card = {
            "contact-card-tests",
            "contact-card-clippy",
            "contact-card-no-std",
            "contact-card-example",
        }
        identities = {
            "identities-clippy",
            "identity-bindings-tests",
            "identity-bindings-clippy",
            "identity-bindings-clippy-all-profiles",
        }
        swift = {
            "identity-bindings-swift-keys",
            "identity-bindings-swift-catalog",
            "identity-bindings-swift-key-card",
            "identity-bindings-swift-catalog-card",
        }
        for system, host_identities in (
            ("Linux", {"identities-tests-linux"}),
            ("Darwin", {"identities-tests-macos"} | swift),
            ("Windows", set()),
        ):
            with self.subTest(system=system):
                self.assertEqual(
                    self.standalone_suites({"prns-contact-card/src/lib.rs"}, system),
                    contact_card | identities | host_identities,
                )
        self.assertIn("root Clippy", self.gate_names({"prns-contact-card/src/lib.rs"}))

    def test_identities_change_selects_only_identities_suites(self) -> None:
        bindings = {
            "identity-bindings-tests",
            "identity-bindings-clippy",
            "identity-bindings-clippy-all-profiles",
        }
        self.assertEqual(
            self.standalone_suites({"prns-identities/core/src/lib.rs"}, "Linux"),
            {"identities-clippy", "identities-tests-linux", "identities-no-std"} | bindings,
        )

    def test_uniffi_tooling_change_selects_only_the_swift_checks(self) -> None:
        self.assertEqual(
            self.standalone_suites({"tools/uniffi/tooling.py"}, "Darwin"),
            {
                "identity-bindings-swift-keys",
                "identity-bindings-swift-catalog",
                "identity-bindings-swift-key-card",
                "identity-bindings-swift-catalog-card",
            },
        )

    def test_unrelated_change_selects_no_standalone_suites(self) -> None:
        self.assertEqual(self.standalone_suites({"docs/index.md"}, "Linux"), set())

    def test_group_change_selects_the_group_suites_for_its_platform(self) -> None:
        portable = {
            "group-communication-tests",
            "group-communication-clippy",
            "group-headless-process",
            "group-local-consumer",
            "group-mls-adapter-tests",
            "group-mls-adapter-clippy",
            "group-mls-adapter-portable-thumb",
            "group-mls-adapter-portable-riscv",
            "group-native-bindings",
        }
        foreign = {"group-native-bindings-swift", "group-native-bindings-kotlin"}
        for system, expected in (
            ("Linux", portable),
            ("Darwin", portable | foreign),
            ("Windows", portable),
        ):
            with self.subTest(system=system):
                self.assertEqual(
                    self.group_suites({"prns-groups/store/src/lib.rs"}, system), expected
                )
        self.assertEqual(self.standalone_suites({"prns-groups/store/src/lib.rs"}, "Linux"), set())

    def test_dependency_change_selects_only_the_group_suites_that_link_it(self) -> None:
        self.assertEqual(
            self.group_suites({"prns-contact-card/src/lib.rs"}, "Linux"),
            {
                "group-communication-tests",
                "group-communication-clippy",
                "group-headless-process",
                "group-native-bindings",
            },
        )
        self.assertEqual(
            self.group_suites({"tools/uniffi/tooling.py"}, "Darwin"),
            {"group-native-bindings-swift", "group-native-bindings-kotlin"},
        )
        self.assertEqual(self.group_suites({"docs/index.md"}, "Darwin"), set())

    def test_sdk_suites_follow_the_registered_source_and_platform_inputs(self) -> None:
        manifest = parity.tomllib.loads((ROOT / "validation/manifest.toml").read_text())
        for platform, tag in (("Linux", "linux"), ("Darwin", "macos"), ("Windows", "windows")):
            for path in ("prns-expo/src/index.native.ts", "tools/uniffi/react-native.json",
                         "prns-expo/image/Cargo.toml"):
                expected = {
                    suite["id"] for suite in manifest["suite"]
                    if suite["id"].startswith("expo-") and "pr" in suite["tiers"]
                    and suite["platform"] in {"any", tag}
                    and any(path == source or path.startswith(source.rstrip("/") + "/")
                            for source in suite["inputs"])
                }
                with self.subTest(platform=platform, path=path):
                    self.assertEqual(self.sdk_suites({path}, platform), expected)
        for path in ("validation/security/mpl_sources.py", "release/licenses/rust-mpl-sources.json"):
            self.assertIn("third-party notice inputs", self.gate_names({path}))

    def test_sdk_suites_build_the_javascript_package_first(self) -> None:
        with mock.patch.object(parity.host_platform, "system", return_value="Darwin"):
            gates = parity.plan_for_paths({"prns-expo/src/index.native.ts", "prns-js/src/index.ts"}).gates
        names = [gate.name for gate in gates]
        build = names.index("Expo SDK JavaScript package build")
        self.assertLess(names.index("JavaScript clean generated output"), build)
        self.assertLess(build, names.index("Expo SDK suites"))
        self.assertEqual(gates[build].command, ("npm", "run", "build:code"))
        self.assertEqual(gates[build].cwd, parity.ROOT / "prns-js")
        self.assertNotIn("Expo SDK JavaScript package build", self.gate_names({"docs/index.md"}))

    def test_sdk_native_images_run_before_the_suites_that_package_them(self) -> None:
        paths = {"prns-expo/src/index.native.ts"}
        order = ["Expo SDK JavaScript package build", "Expo SDK native images", "Expo SDK suites"]
        for system, images in (("Darwin", {"expo-apple-image"}), ("Linux", {"expo-android-image"})):
            with self.subTest(system=system):
                with mock.patch.object(parity.host_platform, "system", return_value=system):
                    names = [gate.name for gate in parity.plan_for_paths(paths).gates]
                start = names.index(order[0])
                self.assertEqual(names[start : start + 3], order)
                self.assertEqual(self.library_suites(paths, system, order[1]), images)
                packaged = self.library_suites(paths, system, order[2])
                self.assertFalse(any(suite.endswith("-image") for suite in packaged))

    def test_service_runtime_change_selects_its_suites_for_its_platform(self) -> None:
        clippy = {
            "service-runtime-clippy",
            "service-runtime-clippy-default",
            "service-runtime-bindings-clippy",
            "service-runtime-bindings-clippy-default",
        }
        tests = {
            "service-runtime-tests",
            "service-runtime-tests-default",
            "service-runtime-bindings-tests",
        }
        swift = {
            "service-runtime-bindings-swift",
            "service-runtime-bindings-connections-swift",
        }
        for system, expected in (
            ("Linux", clippy | tests),
            ("Darwin", clippy | swift),
            ("Windows", clippy),
        ):
            with self.subTest(system=system):
                self.assertEqual(
                    self.service_suites({"prns-service-runtime/src/lib.rs"}, system), expected
                )

    def test_service_runtime_bindings_change_skips_the_crate_suites(self) -> None:
        self.assertEqual(
            self.service_suites({"prns-service-runtime/bindings/uniffi/src/lib.rs"}, "Linux"),
            {
                "service-runtime-bindings-tests",
                "service-runtime-bindings-clippy",
                "service-runtime-bindings-clippy-default",
            },
        )
        self.assertEqual(
            self.service_suites({"prns-service-runtime/tests/runtime/main.rs"}, "Linux"),
            {
                "service-runtime-tests",
                "service-runtime-tests-default",
                "service-runtime-clippy",
                "service-runtime-clippy-default",
            },
        )
        self.assertEqual(
            self.service_suites({"tools/uniffi/tooling.py"}, "Darwin"),
            {"service-runtime-bindings-swift", "service-runtime-bindings-connections-swift"},
        )
        self.assertEqual(self.service_suites({"docs/index.md"}, "Darwin"), set())

    def test_core_change_checks_root_feature_and_native_consumers(self) -> None:
        names = self.gate_names({"prns-core/src/engine.rs"})

        self.assertIn("root Clippy", names)
        self.assertIn("prns-core external-allocation lane", names)
        self.assertIn("Node native binding Clippy", names)
        self.assertIn("Tokio runtime all-features Clippy", names)
        self.assertIn("Tokio umbrella feature-family Clippy", names)
        self.assertIn("validation integration capstones Clippy", names)
        self.assertIn("validation integration capstones tests", names)
        self.assertIn("prnsd all-features Clippy", names)
        self.assertIn("prns-wasm wasm32 Clippy", names)
        self.assertIn("JavaScript browser package smoke", names)
        self.assertIn("embedded resource matrix", names)
        self.assertIn("embedded resource summary", names)
        self.assertIn("embedded baseline contracts", names)
        self.assertIn("Embassy runtime Clippy", names)
        self.assertIn("unsafe dependency inventory", names)

    def test_generated_contract_change_checks_both_language_consumers(self) -> None:
        names = self.gate_names({"prns-host/schema/host-contract-v1.json"})

        self.assertIn("JavaScript clean generated output", names)
        self.assertIn("JavaScript and TypeScript contract check", names)
        self.assertIn("JVM binding compile", names)
        self.assertIn("Swift host contract smoke", names)

    def test_embassy_ble_host_tests_cover_shared_and_embedded_dependencies(self) -> None:
        for path in (
            "Cargo.toml",
            "Cargo.lock",
            "prns-core/src/interfaces/bluetooth_auto/receive/mod.rs",
            "prns-interfaces/impls/embassy/src/bluetooth_auto/runtime/duplex/mod.rs",
            "prns-interfaces/impls/embassy/Cargo.lock",
            "prns-runtime/core/src/runtime/mod.rs",
            "prns-runtime/impls/embassy/src/lib.rs",
            "validation/manifest.toml",
            "validation/hygiene/pre-push-ci-parity.py",
            ".github/workflows/ci.yml",
        ):
            with self.subTest(path=path):
                gates = parity.plan_for_paths({path}).gates
                selected = tuple(
                    gate for gate in gates if gate.name == "Embassy BLE host tests"
                )
                self.assertEqual(
                    selected,
                    (
                        parity.Gate(
                            "Embassy BLE host tests",
                            (
                                "python3",
                                "validation/run.py",
                                "run",
                                "--suite",
                                "bluetooth-auto-embassy",
                            ),
                        ),
                    ),
                )
        self.assertNotIn(
            "Embassy BLE host tests",
            self.gate_names({"prns-interfaces/impls/tokio/src/bluetooth_auto/runtime.rs"}),
        )

    def test_virtual_device_simulation_covers_both_runtime_lanes(self) -> None:
        for path in (
            "validation/simulation/tests/embassy_ble/main.rs",
            "personal-rns/src/lib.rs",
            "prns-core/src/interfaces/bluetooth_auto/handshake.rs",
            "prns-runtime/impls/tokio/src/runtime/interface_store.rs",
            "prns-runtime/impls/embassy/src/lib.rs",
            "prns-interfaces/impls/tokio/src/bluetooth_auto/runtime.rs",
            "prns-interfaces/impls/embassy/src/bluetooth_auto/runtime/mod.rs",
        ):
            with self.subTest(path=path):
                self.assertIn(
                    "virtual device simulation Clippy", self.gate_names({path})
                )
                selected = tuple(
                    gate
                    for gate in parity.plan_for_paths({path}).gates
                    if gate.name == "virtual device simulation"
                )
                self.assertEqual(
                    selected,
                    (
                        parity.Gate(
                            "virtual device simulation",
                            (
                                "python3", "validation/run.py", "run", "--suite",
                                "virtual-device-simulation",
                            ),
                        ),
                    ),
                )
        self.assertNotIn("virtual device simulation", self.gate_names({"README.md"}))

    def test_swift_binding_change_runs_contract_smoke(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-host/bindings/swift/Sources/PersonalRns/Command.swift"}
        ).gates
        gate = next(
            gate for gate in gates if gate.name == "Swift host contract smoke"
        )

        self.assertEqual(gate.cwd, ROOT)
        self.assertEqual(
            gate.command,
            (
                "python3",
                "-m",
                "validation.interop.cases.host_swift_contract_smoke",
            ),
        )

    def test_lockfile_change_runs_scoped_policy_and_unsafe_checks(self) -> None:
        gates = parity.plan_for_paths({"prnsd/Cargo.lock"}).gates
        names = {gate.name for gate in gates}

        self.assertIn("license policy parity", names)
        self.assertIn("dependency policy (prnsd/Cargo.lock)", names)
        self.assertIn("unsafe dependency inventory", names)
        self.assertIn("third-party notice inputs", names)
        policy = next(
            gate
            for gate in gates
            if gate.name == "dependency policy (prnsd/Cargo.lock)"
        )
        self.assertEqual(
            policy.command[-4:],
            ("advisories", "licenses", "sources", "bans"),
        )

    def test_embassy_change_links_the_exact_resource_matrix(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-runtime/impls/embassy/src/runtime/request_runner.rs"}
        ).gates
        names = {gate.name for gate in gates}

        self.assertIn("embedded resource matrix", names)
        gate = next(gate for gate in gates if gate.name == "Embassy runtime Clippy")
        self.assertEqual(gate.cwd, ROOT / "prns-runtime/impls/embassy")
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            gate.command,
            (
                "cargo",
                "clippy",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
        )

    def test_memory_catalog_and_toolchain_changes_link_the_resource_matrix(self) -> None:
        for path in (
            "personal-hopspot/memory/src/profiles/nrf52840.rs",
            "prns-flash-manifest/src/catalog.rs",
            "personal-hopspot/builder/src/toolchain.rs",
            "tools/release/release-esp-toolchain-identity.sh",
        ):
            with self.subTest(path=path):
                gates = parity.plan_for_paths({path}).gates
                gate = next(
                    gate for gate in gates if gate.name == "embedded resource matrix"
                )
                self.assertEqual(
                    gate.command,
                    (
                        "./tools/prns",
                        "build",
                        "embedded",
                        "resources",
                        "report",
                        "--all",
                    ),
                )
                summary = next(
                    gate for gate in gates if gate.name == "embedded resource summary"
                )
                self.assertEqual(
                    summary.command,
                    (
                        "./tools/prns",
                        "build",
                        "embedded",
                        "resources",
                        "summarize",
                        "--reports",
                        "target/flash-artifacts/resources/configured/reports",
                        "--output",
                        "target/flash-artifacts/resources/pre-push-matrix",
                    ),
                )
                self.assertLess(gates.index(gate), gates.index(summary))
                baseline = next(
                    gate for gate in gates if gate.name == "embedded baseline contracts"
                )
                self.assertEqual(baseline.phase, parity.GatePhase.PREFLIGHT)
                self.assertLess(gates.index(baseline), gates.index(gate))

    def test_shared_component_runs_miri_and_every_target_isa_suite(self) -> None:
        plan = parity.plan_for_paths(
            {"prns-interfaces/impls/embassy/src/radios/sx126x.rs"}
        )
        miri = next(gate for gate in plan.gates if gate.name == "embedded Miri")
        isa = next(
            gate for gate in plan.gates if gate.name == "embedded target-ISA"
        )
        self.assertEqual(
            miri.command,
            (
                "python3",
                "validation/run.py",
                "run",
                "--suite",
                "embedded-miri-quick",
            ),
        )
        self.assertEqual(
            miri.env,
            (("PRNS_EMBEDDED_MIRI_PROVISIONING", "require-existing"),),
        )
        self.assertEqual(
            isa.command,
            (
                "python3",
                "validation/run.py",
                "run",
                "--suite",
                "embedded-isa-thumbv7em",
                "--suite",
                "embedded-isa-riscv32imac",
                "--suite",
                "embedded-isa-xtensa-esp32s3",
            ),
        )

    def test_board_change_runs_only_its_selected_target_isa_suite(self) -> None:
        plan = parity.plan_for_paths(
            {"personal-hopspot/embedded/nrf52840/src/bin/t096.rs"}
        )
        isa = next(
            gate for gate in plan.gates if gate.name == "embedded target-ISA"
        )
        self.assertEqual(
            isa.command,
            (
                "python3",
                "validation/run.py",
                "run",
                "--suite",
                "embedded-isa-thumbv7em",
            ),
        )
        self.assertFalse(any(gate.name == "embedded Miri" for gate in plan.gates))

    def test_pre_push_plan_preserves_the_classifier_result_and_defers_pilots(self) -> None:
        paths = {"personal-hopspot/memory/src/profiles/nrf52840/mod.rs"}
        plan = parity.plan_for_paths(paths)
        self.assertEqual(plan.assurance, parity.selection_for_paths(paths))
        self.assertEqual(
            plan.assurance.suite_ids(parity.Lane.PILOTS),
            ("embedded-platform-nrf52840",),
        )
        self.assertFalse(any("platform" in gate.name for gate in plan.gates))

        output = io.StringIO()
        with mock.patch.object(
            parity, "changed_paths", return_value=paths
        ), mock.patch.object(
            sys,
            "argv",
            [
                "pre-push-ci-parity.py",
                "--update",
                "a" * 40,
                "b" * 40,
                "--plan",
            ],
        ), redirect_stdout(output):
            self.assertEqual(parity.main(), 0)
        rendered = output.getvalue()
        self.assertIn("selected resources suites", rendered)
        self.assertIn("embedded-builds", rendered)
        self.assertIn("selected isa suites", rendered)
        self.assertIn("embedded-isa-thumbv7em", rendered)
        self.assertIn("deferred scheduled/release pilots", rendered)
        self.assertIn("embedded-platform-nrf52840", rendered)
        self.assertEqual(
            rendered.count(
                "matched personal-hopspot/memory/src/profiles/nrf52840/mod.rs"
            ),
            4,
        )

    def test_pilot_only_change_is_reported_even_without_an_executed_gate(self) -> None:
        paths = {
            "validation/hardening/embedded_platform/platform/nrf52840.py"
        }
        plan = parity.plan_for_paths(paths)
        self.assertEqual(plan.gates, ())

        output = io.StringIO()
        with mock.patch.object(
            parity, "changed_paths", return_value=paths
        ), mock.patch.object(
            sys,
            "argv",
            [
                "pre-push-ci-parity.py",
                "--update",
                "a" * 40,
                "b" * 40,
                "--plan",
            ],
        ), redirect_stdout(output):
            self.assertEqual(parity.main(), 0)

        rendered = output.getvalue()
        self.assertIn("deferred scheduled/release pilots", rendered)
        self.assertIn("embedded-platform-nrf52840", rendered)
        self.assertNotIn("no additional CI lanes selected", rendered)

    def test_tokio_runtime_change_runs_all_features_clippy(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-runtime/impls/tokio/src/manifold/driver/mod.rs"}
        ).gates
        gate = next(
            gate for gate in gates if gate.name == "Tokio runtime all-features Clippy"
        )

        self.assertEqual(gate.cwd, ROOT / "prns-runtime/impls/tokio")
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            gate.command,
            (
                "cargo",
                "clippy",
                "--all-features",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
        )

    def test_tokio_runtime_change_runs_umbrella_feature_family_clippy(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-runtime/impls/tokio/src/manifold/driver/mod.rs"}
        ).gates
        gate = next(
            gate
            for gate in gates
            if gate.name == "Tokio umbrella feature-family Clippy"
        )

        self.assertEqual(gate.cwd, ROOT)
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            gate.command,
            (
                "cargo",
                "clippy",
                "-p",
                "personal-rns",
                "--features",
                "tokio-host,tcp,udp,wifi-auto,shared-instance",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
        )

    def test_runtime_change_runs_validation_integration_capstones_clippy(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-runtime/impls/tokio/src/manifold/driver/mod.rs"}
        ).gates
        gate = next(
            gate
            for gate in gates
            if gate.name == "validation integration capstones Clippy"
        )

        self.assertEqual(gate.cwd, ROOT / "validation/integration")
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            gate.command,
            (
                "cargo",
                "clippy",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
        )

        tests = next(
            candidate
            for candidate in gates
            if candidate.name == "validation integration capstones tests"
        )
        self.assertEqual(tests.cwd, ROOT / "validation/integration")
        self.assertEqual(tests.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            tests.command,
            ("cargo", "test", "--locked", "--", "--test-threads=1"),
        )

    def test_manifest_change_runs_fast_notice_check_before_compilation(self) -> None:
        gates = parity.plan_for_paths({"prnsd/Cargo.toml"}).gates
        notice = next(gate for gate in gates if gate.name == "third-party notice inputs")
        compile_gate = next(gate for gate in gates if gate.name == "prnsd all-features Clippy")

        self.assertEqual(notice.phase, parity.GatePhase.PREFLIGHT)
        self.assertEqual(
            notice.command,
            (
                "./tools/prns",
                "repo",
                "notices",
                "check-inputs",
            ),
        )
        self.assertLess(gates.index(notice), gates.index(compile_gate))

    def test_phase_selection_runs_only_the_requested_cost_class(self) -> None:
        paths = {"prns-core/src/engine.rs", "Cargo.toml"}
        executed: list[str] = []

        def run(command: tuple[str, ...], **_kwargs: object) -> mock.Mock:
            executed.append(command[0])
            return mock.Mock(returncode=0)

        with mock.patch.object(
            parity, "changed_paths", return_value=paths
        ), mock.patch.object(
            parity.subprocess, "run", side_effect=run
        ), mock.patch.object(
            sys,
            "argv",
            [
                "pre-push-ci-parity.py",
                "--update",
                "a" * 40,
                "b" * 40,
                "--phase",
                "preflight",
            ],
        ), redirect_stdout(io.StringIO()):
            self.assertEqual(parity.main(), 0)

        self.assertTrue(executed)
        self.assertEqual(
            executed,
            [gate.command[0] for gate in parity.plan_for_paths(paths).gates if gate.phase is parity.GatePhase.PREFLIGHT],
        )

    def test_runtime_change_runs_prnsd_all_features_clippy(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-runtime/core/src/runtime/observability.rs"}
        ).gates
        gate = next(
            gate for gate in gates if gate.name == "prnsd all-features Clippy"
        )

        self.assertEqual(gate.cwd, ROOT / "prnsd")
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            gate.command,
            (
                "cargo",
                "clippy",
                "--workspace",
                "--all-features",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
        )

    def test_core_change_runs_prns_wasm_wasm32_clippy(self) -> None:
        gates = parity.plan_for_paths({"prns-core/src/engine.rs"}).gates
        gate = next(gate for gate in gates if gate.name == "prns-wasm wasm32 Clippy")

        self.assertEqual(gate.cwd, ROOT / "prns-wasm")
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(
            gate.command,
            (
                "cargo",
                "clippy",
                "--target",
                "wasm32-unknown-unknown",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
        )

    def test_runtime_change_runs_javascript_browser_package_smoke(self) -> None:
        gates = parity.plan_for_paths(
            {"prns-runtime/core/src/runtime/observability.rs"}
        ).gates
        gate = next(
            gate
            for gate in gates
            if gate.name == "JavaScript browser package smoke"
        )

        self.assertEqual(gate.cwd, ROOT / "prns-js")
        self.assertEqual(gate.env, (("RUSTFLAGS", "-D warnings --cfg aes_armv8"),))
        self.assertEqual(gate.command, ("npm", "run", "test:browser:full"))

    def test_documentation_change_has_no_additional_ci_lane(self) -> None:
        self.assertEqual(self.gate_names({"docs/architecture.md"}), set())

    def test_app_suites_stay_out_of_every_pre_push_gate(self) -> None:
        # The PRNS Chat suites run in the path-filtered app workflow only, so an
        # app change, or a shared change the app consumes, adds none of them here.
        app_suites = {
            suite["id"]
            for suite in parity.tomllib.loads(
                (ROOT / "validation" / "manifest.toml").read_text(encoding="utf-8")
            )["suite"]
            if suite.get("group") == "prns-chat"
        }
        self.assertTrue(app_suites)
        for paths in (
            {"applications/prns/app/src/IdentityPanel.tsx"},
            {"applications/prns/chat-app/src/lib.rs", "applications/Cargo.lock"},
            {"prns-service-runtime/src/lib.rs", "prns-expo/src/index.ts", "tools/uniffi/tooling.py"},
        ):
            for system in ("Darwin", "Linux"):
                with self.subTest(paths=sorted(paths), system=system):
                    with mock.patch.object(parity.host_platform, "system", return_value=system):
                        gates = parity.plan_for_paths(paths).gates
                    selected = {
                        part for gate in gates for part in gate.command if part in app_suites
                    }
                    self.assertEqual(selected, set())


if __name__ == "__main__":
    unittest.main()
