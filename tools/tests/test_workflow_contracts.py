from __future__ import annotations

import gzip
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "validation" / "release" / "workflow-contracts.py"
SPEC = importlib.util.spec_from_file_location("workflow_contracts", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
contracts = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = contracts
SPEC.loader.exec_module(contracts)


class CloudflareDeploymentTargetTests(unittest.TestCase):
    def test_domain_target_uses_all_pages_and_rejects_invalid_matches(self) -> None:
        workflow = (ROOT / ".github/workflows/site-release.yml").read_text()
        step = workflow.split("      - name: Resolve the Pages project that owns the public domain\n", 1)[1]
        shell = textwrap.dedent(step.split("        run: |\n", 1)[1].split("      - name:", 1)[0])
        code = shell.split("python3 - <<'PYTHON'\n", 1)[1].rsplit("\nPYTHON", 1)[0]
        project = {"name": "public-site", "production_branch": "production", "domains": ["prns.dev"]}
        unrelated = {"name": "preview", "production_branch": "main", "domains": ["preview.pages.dev"]}
        cases = [
            ("later page", [[unrelated] * 10, [project]], "project=public-site\nbranch=production\n"),
            ("empty final page", [[unrelated] * 9 + [project], []], "project=public-site\nbranch=production\n"),
            ("API rejection", [{"error": "Invalid page size"}], None),
            ("missing", [[unrelated]], None),
            ("ambiguous", [[project, project]], None),
            ("invalid branch", [[{**project, "production_branch": "main\ninjected=value"}]], None),
        ]
        fixture = textwrap.dedent("""\
            from io import StringIO
            import json
            import sys
            from unittest.mock import patch
            from urllib.error import HTTPError
            from urllib.parse import parse_qs, urlsplit

            pages = json.load(sys.stdin)
            def response(request, timeout):
                assert request.get_header("Authorization") == "Bearer fixture-token"
                assert request.get_header("User-agent") == "prns-release-deploy/1"
                query = parse_qs(urlsplit(request.full_url).query)
                assert query["per_page"] == ["10"]
                page = int(query["page"][0])
                if isinstance(pages[page - 1], dict):
                    raise HTTPError(request.full_url, 400, "Bad Request", {}, StringIO(json.dumps({
                        "errors": [{"code": 123, "message": pages[page - 1]["error"]}],
                    })))
                return StringIO(json.dumps({
                    "success": True,
                    "result": pages[page - 1],
                }))
            with patch("urllib.request.urlopen", side_effect=response):
                exec(CODE)
        """).replace("CODE", repr(code))
        for name, pages, expected in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "outputs"
                result = subprocess.run(
                    [sys.executable, "-c", fixture],
                    input=json.dumps(pages),
                    text=True,
                    capture_output=True,
                    env={
                        **os.environ,
                        "CLOUDFLARE_API_TOKEN": "fixture-token",
                        "CLOUDFLARE_ACCOUNT_ID": "fixture-account",
                        "CLOUDFLARE_SITE_HOST": "prns.dev",
                        "GITHUB_OUTPUT": str(output),
                    },
                )
                self.assertNotIn("fixture-token", result.stdout + result.stderr)
                if expected is None:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(output.exists())
                    if name == "API rejection":
                        self.assertIn("Invalid page size", result.stderr)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(output.read_text(), expected)


class SuiteFinalizationCustodyTests(unittest.TestCase):
    def test_suite_sign_stages_the_bundled_hotfix_qualification_helper(self) -> None:
        workflow = (ROOT / ".github/workflows/suite-sign.yml").read_text()
        self.assertIn("stage target/flasher/candidate/qualification/flasher_hotfix.py", workflow)

    def test_stable_promotion_compares_canonical_inventory_and_rejects_changes(self) -> None:
        workflow = (ROOT / ".github/workflows/suite-promote.yml").read_text()
        initial = workflow.split("      - name: Verify exact prerelease identity and download all assets\n", 1)[1]
        initial = textwrap.dedent(initial.split("        run: |\n", 1)[1].split("      - name:", 1)[0])
        final = workflow.split("      - name: Mark the verified GitHub Release stable without replacing assets\n", 1)[1]
        final = textwrap.dedent(final.split("        run: |\n", 1)[1])
        assets = [{"name": "native.tar.gz", "size": 7, "digest": "sha256:" + "c" * 64}]
        for changed in ["unchanged", "before", "after"]:
            with self.subTest(change=changed), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "VERSION").write_text("0.3.8\n")
                gh = root / "gh"
                gh.write_text("#!" + sys.executable + "\n" + textwrap.dedent('''\
                    import json, os, sys
                    from pathlib import Path
                    args = sys.argv[1:]
                    marker = Path('edited')
                    if args[:2] == ['release', 'download']:
                        raise SystemExit(0)
                    if args[:2] == ['release', 'edit']:
                        marker.write_text('edited')
                        raise SystemExit(0)
                    if args[:2] != ['release', 'view']:
                        raise SystemExit('unexpected operation')
                    if len(args) not in [5, 7] or args[3] != '--json' or len(args) == 7 and args[5] != '--jq':
                        raise SystemExit('unsupported release view arguments')
                    fields = args[args.index('--json') + 1]
                    assets = json.loads(os.environ['ASSET_FIXTURE'])
                    changed = os.environ['CHANGE_FIXTURE']
                    if fields == 'assets' and (changed == 'before' or changed == 'after' and marker.exists()):
                        assets[0]['size'] += 1
                    data = {'isDraft': False, 'isPrerelease': not marker.exists(),
                        'targetCommitish': 'a' * 40, 'assets': assets}
                    if '--jq' in args:
                        value = data['isPrerelease'] if fields == 'isPrerelease' else assets
                    else:
                        value = {field: data[field] for field in fields.split(',')}
                    print(json.dumps(value, separators=(',', ':')))
                    '''))
                gh.chmod(0o700)
                result = subprocess.run(["bash", "-e", "-c", initial + "\n" + final], cwd=root,
                    capture_output=True, text=True, env={**os.environ,
                        "PATH": str(root) + os.pathsep + os.environ["PATH"],
                        "SOURCE_COMMIT": "a" * 40, "ASSET_FIXTURE": json.dumps(assets),
                        "CHANGE_FIXTURE": changed})
                self.assertEqual(result.returncode == 0, changed == "unchanged", result.stderr)
                self.assertEqual((root / "edited").exists(), changed != "before")

    def test_anonymous_pulls_bind_both_platforms_to_the_verified_index(self) -> None:
        workflow = (ROOT / ".github/workflows/suite-promote.yml").read_text()
        block = workflow.split("      - name: Prove public anonymous pulls on both architectures\n", 1)[1]
        script = textwrap.dedent(block.split("        run: |\n", 1)[1].split("      - uses:", 1)[0])
        manifests = [{"platform": {"os": "linux", "architecture": architecture},
            "digest": "sha256:" + character * 64}
            for architecture, character in [("amd64", "a"), ("arm64", "b"), ("unknown", "c")]]
        cases = {"both-platforms": manifests, "missing-arm64": manifests[:1],
            "duplicate-amd64": manifests + [manifests[0]], "wrong-index-digest": manifests}
        for name, descriptors in cases.items():
            with self.subTest(case=name), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                index = root / "index.json"
                index.write_text(json.dumps({"schemaVersion": 2, "manifests": descriptors}))
                digest = "sha256:" + hashlib.sha256(index.read_bytes()).hexdigest()
                expected = "sha256:" + "d" * 64 if name == "wrong-index-digest" else digest
                skopeo = root / "skopeo"
                skopeo.write_text('#!/bin/sh\ncat "$IMAGE_INDEX_FIXTURE"\n')
                skopeo.chmod(0o700)
                store = root / "docker-store.json"
                docker = root / "docker"
                docker.write_text("#!" + sys.executable + "\n" + textwrap.dedent('''\
                    import json, os, sys
                    from pathlib import Path
                    args = sys.argv[1:]
                    if args == ['logout', 'ghcr.io']:
                        raise SystemExit(0)
                    if len(args) != 4 or args[:2] != ['pull', '--platform']:
                        raise SystemExit('unexpected Docker operation')
                    path = Path(os.environ['DOCKER_STORE_FIXTURE'])
                    stored = json.loads(path.read_text()) if path.exists() else {}
                    platform, reference = args[2:]
                    if reference in stored and stored[reference] != platform:
                        raise SystemExit('cannot overwrite digest ' + reference)
                    stored[reference] = platform
                    path.write_text(json.dumps(stored))
                    '''))
                docker.chmod(0o700)
                result = subprocess.run(["bash", "-e", "-c",
                    script.replace("${{ inputs.image_digest }}", expected)], cwd=root,
                    capture_output=True, text=True, env={**os.environ,
                        "PATH": str(root) + os.pathsep + os.environ["PATH"],
                        "RUNNER_TEMP": directory, "IMAGE_INDEX_FIXTURE": str(index),
                        "DOCKER_STORE_FIXTURE": str(store)})
                self.assertEqual(result.returncode == 0, name == "both-platforms", result.stderr)
                if name == "both-platforms":
                    self.assertEqual(json.loads(store.read_text()), {
                        "ghcr.io/kenakafrosty/prnsd@sha256:" + "a" * 64: "linux/amd64",
                        "ghcr.io/kenakafrosty/prnsd@sha256:" + "b" * 64: "linux/arm64"})
                else:
                    self.assertFalse(store.exists(), result.stderr)

    def test_prerelease_assets_are_staged_in_a_fresh_checkout(self) -> None:
        workflow = (ROOT / ".github/workflows/suite-promote.yml").read_text()
        block = workflow.split("      - name: Verify exact prerelease identity and download all assets\n", 1)[1]
        script = textwrap.dedent(block.split("        run: |\n", 1)[1].split("      - name:", 1)[0])
        commit = "a" * 40
        for source in [commit, "b" * 40]:
            with self.subTest(source=source), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                checkout = root / "checkout"
                checkout.mkdir()
                (checkout / "VERSION").write_text("0.3.8\n")
                fixture = root / "release.json"
                assets = [{"name": "native.tar.gz", "size": 7, "digest": "sha256:" + "c" * 64}]
                fixture.write_text(json.dumps({"isDraft": False, "isPrerelease": True,
                    "targetCommitish": source, "assets": assets}))
                archive = root / "native.tar.gz"
                archive.write_bytes(b"archive")
                gh = root / "gh"
                gh.write_text('#!/bin/sh\ncase "$1 $2" in\n'
                    '  "release view") cat "$RELEASE_FIXTURE" ;;\n'
                    '  "release download") cp "$ASSET_FIXTURE" "$5/native.tar.gz" ;;\n'
                    '  *) exit 2 ;;\nesac\n')
                gh.chmod(0o700)
                result = subprocess.run(["bash", "-e", "-c", script], cwd=checkout,
                    capture_output=True, text=True, env={**os.environ,
                        "PATH": str(root) + os.pathsep + os.environ["PATH"],
                        "SOURCE_COMMIT": commit, "RELEASE_FIXTURE": str(fixture),
                        "ASSET_FIXTURE": str(archive)})
                self.assertEqual(result.returncode == 0, source == commit, result.stderr)
                if source == commit:
                    self.assertEqual(json.loads((checkout / "target/assets-before.json").read_text()), assets)
                    self.assertEqual((checkout / "target/release-assets/native.tar.gz").read_bytes(), b"archive")

    def test_run_custody_uses_real_api_fields_without_dispatch_inputs(self) -> None:
        workflow = (ROOT / ".github/workflows/suite-promote.yml").read_text()
        block = workflow.split("      - name: Verify protected flasher release finalization custody\n", 1)[1]
        script = textwrap.dedent(block.split("        run: |\n", 1)[1].split("          gh api \\\n", 1)[0])
        commit = "a" * 40
        script = script.replace("${{ inputs.flasher_finalization_run_id }}", "123")
        script = script.replace("${{ inputs.flasher_acceptance_commit }}", commit)
        run = {
            "id": 123, "path": ".github/workflows/flasher-finalize-evidence.yml",
            "event": "workflow_dispatch", "status": "completed", "conclusion": "success",
            "head_repository": {"full_name": "owner/repo"},
            "head_branch": "main", "head_sha": commit,
        }
        changes = {
            "correct": {}, "id": {"id": 124}, "commit": {"head_sha": "b" * 40},
            "branch": {"head_branch": "trunk"}, "repository": {"head_repository": {"full_name": "other/repo"}},
            "path": {"path": ".github/workflows/other.yml"}, "event": {"event": "pull_request"},
            "pending": {"status": "in_progress"}, "failed": {"conclusion": "failure"},
        }
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            gh = root / "gh"
            gh.write_text('#!/bin/sh\ncat "$WORKFLOW_RUN_FIXTURE"\n')
            gh.chmod(0o700)
            fixture = root / "run.json"
            for name, change in changes.items():
                fixture.write_text(json.dumps({**run, **change}))
                with self.subTest(change=name):
                    result = subprocess.run(["bash", "-e", "-c", script], capture_output=True, text=True,
                        env={**os.environ, "PATH": str(root) + os.pathsep + os.environ["PATH"],
                             "RUNNER_TEMP": directory, "GITHUB_REPOSITORY": "owner/repo",
                             "WORKFLOW_RUN_FIXTURE": str(fixture)})
                    self.assertEqual(result.returncode == 0, name == "correct", result.stderr)


class WorkflowCompilerEnvironmentTests(unittest.TestCase):
    def test_rejects_workflow_global_rustflags(self) -> None:
        workflow = """name: ci
env:
  RUSTFLAGS: \"-D warnings --cfg aes_armv8\"
jobs:
  embedded:
    runs-on: ubuntu-latest
    steps:
      - run: cargo check --target thumbv7em-none-eabihf
"""

        self.assertEqual(
            contracts.validate_ci_compiler_environment(workflow),
            [
                "ci.yml must not define workflow-global RUSTFLAGS; cross-toolchain jobs "
                "inherit them"
            ],
        )

    def test_rejects_host_rustflags_on_a_cross_toolchain_job(self) -> None:
        workflow = """name: ci
env:
  CARGO_TERM_COLOR: always
jobs:
  embedded:
    runs-on: ubuntu-latest
    env:
      RUSTFLAGS: \"-D warnings --cfg aes_armv8\"
    steps:
      - run: cargo check --target riscv32imac-unknown-none-elf
"""

        self.assertEqual(
            contracts.validate_ci_compiler_environment(workflow),
            [
                "ci.yml cross-toolchain job embedded must not define host RUSTFLAGS"
            ],
        )

    def test_allows_job_scoped_rustflags_for_host_only_work(self) -> None:
        workflow = """name: ci
env:
  CARGO_TERM_COLOR: always
jobs:
  host:
    runs-on: ubuntu-latest
    env:
      RUSTFLAGS: \"-D warnings --cfg aes_armv8\"
    steps:
      - run: cargo test --workspace --locked
"""

        self.assertEqual(contracts.validate_ci_compiler_environment(workflow), [])


class SwiftSetupTests(unittest.TestCase):
    def test_composite_action_dependencies_require_locked_revisions(self) -> None:
        definition = ROOT / ".github/actions/setup-swift/action.yml"
        read_text = Path.read_text

        def read(path: Path, *args: object, **kwargs: object) -> str:
            text = read_text(path, *args, **kwargs)
            if path == definition:
                return text.replace("364295d9c23900ce04d4e5cc708387921b4e50f9", "main")
            return text

        with mock.patch.object(Path, "read_text", read):
            self.assertEqual(contracts.validate(), [
                ".github/actions/setup-swift/action.yml: swift-actions/setup-swift@main "
                "must use 364295d9c23900ce04d4e5cc708387921b4e50f9"
            ])

    def test_signing_key_import_fails_closed(self) -> None:
        action = (ROOT / ".github/actions/setup-swift/action.yml").read_text()
        script = textwrap.dedent(action.split("      run: |\n", 1)[1].split("    - uses:", 1)[0])
        fingerprint = "E813C892820A6FA13755B268F167DF1ACF9CE069"
        cases = (
            (fingerprint, "0", "0", False, 0, "imported\n"),
            (fingerprint, "0", "0", True, 0, "imported\n"),
            ("0" * 40, "0", "0", False, 1, ""),
            ("0" * 40, "0", "0", True, 1, ""),
            (fingerprint, "1", "0", False, 1, ""),
            (fingerprint, "0", "3", False, 3, "imported\n"),
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            curl = root / "curl"
            curl.write_text(
                '#!/bin/sh\n[ "$SWIFT_TEST_DOWNLOAD_EXIT" = 0 ] || exit "$SWIFT_TEST_DOWNLOAD_EXIT"\n'
                'cp "$SWIFT_TEST_KEY_SOURCE" "$RUNNER_TEMP/swiftly-signing-key.asc"\n'
            )
            curl.chmod(0o700)
            gpg = root / "gpg"
            gpg.write_text(
                '#!/bin/sh\nfor path do :; done\n'
                '[ "$(cat "$path")" = public-key-fixture ] || exit 98\ncase "$*" in\n'
                '*--show-keys*) printf "pub:::::::::\\nfpr:::::::::%s:\\n" "$SWIFT_TEST_FINGERPRINT" ;;\n'
                '*--import*) echo imported; exit "$SWIFT_TEST_IMPORT_EXIT" ;;\n'
                '*) exit 99 ;;\nesac\n'
            )
            gpg.chmod(0o700)
            for key, download_exit, import_exit, compressed, expected_exit, output in cases:
                with self.subTest(key=key, download=download_exit, importing=import_exit, compressed=compressed):
                    payload = b"public-key-fixture\n"
                    source = root / "download"
                    source.write_bytes(gzip.compress(payload) if compressed else payload)
                    result = subprocess.run(
                        ["bash", "-c", script],
                        env={
                            **os.environ,
                            "PATH": f"{root}{os.pathsep}{os.environ['PATH']}",
                            "RUNNER_TEMP": str(root),
                            "SWIFT_TEST_FINGERPRINT": key,
                            "SWIFT_TEST_DOWNLOAD_EXIT": download_exit,
                            "SWIFT_TEST_IMPORT_EXIT": import_exit,
                            "SWIFT_TEST_KEY_SOURCE": str(source),
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual((result.returncode, result.stdout, result.stderr), (expected_exit, output, ""))

    def test_swift_workflows_share_signature_verifying_setup(self) -> None:
        for name in ("host-sdks.yml", "host-sdk-public-qualification.yml"):
            workflow = (ROOT / ".github/workflows" / name).read_text()
            self.assertIn("uses: ./.github/actions/setup-swift", workflow)
            self.assertNotIn("skip-verify-signature", workflow)
        action = (ROOT / ".github/actions/setup-swift/action.yml").read_text()
        self.assertIn("uses: swift-actions/setup-swift@364295d9c23900ce04d4e5cc708387921b4e50f9", action)
        self.assertNotIn("skip-verify-signature", action)


class WorkflowSchedulingTests(unittest.TestCase):
    def test_deployment_deferral_does_not_accept_fake_qualification_inputs(self) -> None:
        workflow = (ROOT / ".github/workflows/suite-promote.yml").read_text()
        block = workflow.split(
            "      - name: Enforce the committed deployment qualification policy\n", 1
        )[1].split("      - name:", 1)[0]
        script = textwrap.dedent(block.split("        run: |\n", 1)[1])
        command = "$(./tools/prns release prnsd distribution -- deployment-policy --format status)"
        self.assertIn(command, script)
        with tempfile.TemporaryDirectory() as temporary:
            cases = (
                ("required", "", "", 1),
                ("required", "12", "a" * 64, 0),
                ("required", "0", "a" * 64, 1),
                ("required", "12", "bad", 1),
                ("deferred", "", "", 0),
                ("deferred", "12", "a" * 64, 1),
                ("deferred", "12", "", 1),
                ("deferred", "", "a" * 64, 1),
                ("passed", "", "", 1),
            )
            for status, run_id, digest, expected in cases:
                with self.subTest(status=status, run_id=run_id, digest=digest):
                    result = subprocess.run(
                        [
                            "bash", "-e", "-o", "pipefail", "-c",
                            script.replace(command, status),
                        ],
                        env={
                            **os.environ,
                            "QUALIFICATION_RUN_ID": run_id,
                            "QUALIFICATION_EVIDENCE_SHA256": digest,
                            "GITHUB_OUTPUT": str(Path(temporary) / "output"),
                        },
                        capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode, expected, result.stderr)

    def workflow_jobs(self, name: str) -> dict[str, str]:
        return dict(contracts.workflow_jobs(
            (ROOT / ".github" / "workflows" / name).read_text(encoding="utf-8")
        ))

    def test_library_suites_run_once_on_their_platform(self) -> None:
        manifest = tomllib.loads((ROOT / "validation/manifest.toml").read_text())
        # Each library suite group has a CI job of the same name.
        for group in ("standalone-libraries", "group-libraries", "service-runtime"):
            with self.subTest(group=group):
                registered = {
                    suite["id"]: suite["platform"]
                    for suite in manifest["suite"]
                    if suite.get("group") == group and "pr" in suite["tiers"]
                }
                job = self.workflow_jobs("ci.yml")[group]
                rows = re.findall(
                    r"(?m)^          - platform: (\w+)\n            runner: ([^\n]+)\n"
                    r"            suites: >-\n((?:              --suite [\w-]+\n)+)",
                    job,
                )
                scheduled: dict[str, str] = {}
                for platform, runner, suites in rows:
                    self.assertEqual(runner.startswith("macos-"), platform == "macos")
                    for suite in re.findall(r"--suite ([\w-]+)", suites):
                        self.assertNotIn(suite, scheduled, f"{suite} runs in more than one row")
                        self.assertIn(registered.get(suite), {"any", platform}, suite)
                        scheduled[suite] = platform
                self.assertEqual(set(scheduled), set(registered))
                self.assertIn(
                    'run: python3 validation/run.py run ${{ matrix.suites }} --expected-sha "$GITHUB_SHA"',
                    job,
                )

    def test_release_gate_requires_every_library_job(self) -> None:
        jobs = self.workflow_jobs("ci.yml")
        gate = jobs["release-critical"]
        for job, variable in (
            ("standalone-libraries", "STANDALONE_LIBRARIES_RESULT"),
            ("group-libraries", "GROUP_LIBRARIES_RESULT"),
            ("service-runtime", "SERVICE_RUNTIME_RESULT"),
        ):
            with self.subTest(job=job):
                self.assertIn(f"      - {job}\n", gate)
                self.assertIn(f"{variable}: ${{{{ needs.{job}.result }}}}", gate)
                self.assertIn(f'"${variable}"', gate)

    def needs(self, block: str) -> set[str]:
        match = re.search(r"(?m)^    needs: (.+)$", block)
        self.assertIsNotNone(match, "job must declare its prerequisites")
        return {job.strip() for job in match.group(1).strip("[]").split(",")}

    def test_only_emulated_suites_wait_for_emulator_preparation(self) -> None:
        for workflow, lane, output, anchor, selector in (
            ("release-readiness.yml", "qualify", "emulated", "qualification-steps",
             "--tier release"),
            ("deep-validation.yml", "hardening", "hardening_emulated", "hardening-steps",
             '--domain hardening --tier "$VALIDATION_TIER"'),
        ):
            with self.subTest(workflow=workflow):
                jobs = self.workflow_jobs(workflow)
                emulated = f"{lane}-emulated"
                self.assertEqual(self.needs(jobs[lane]), {"inventory"})
                self.assertEqual(self.needs(jobs[emulated]), {"inventory", "embedded-emulators"})
                self.assertIn(f"steps: &{anchor}\n", jobs[lane])
                self.assertIn(f"steps: *{anchor}\n", jobs[emulated])
                self.assertIn(f"fromJSON(needs.inventory.outputs.{output})", jobs[emulated])
                self.assertIn(f"{selector} --emulators none)", jobs["inventory"])
                self.assertIn(f"{selector} --emulators required)", jobs["inventory"])
                self.assertTrue({lane, emulated} <= self.needs(jobs["embedded-assurance"]))
                gate = "aggregate" if lane == "qualify" else "deep-validation"
                self.assertTrue({lane, emulated, "embedded-assurance"} <= self.needs(jobs[gate]))
                self.assertIn("    if: always()\n", jobs[gate])
                if lane == "qualify":
                    self.assertIn(
                        'validation/run.py aggregate --tier release --expected-sha "${{ github.sha }}"',
                        jobs[gate],
                    )

    def test_release_setup_keeps_direct_and_nested_tool_consumers(self) -> None:
        qualify = self.workflow_jobs("release-readiness.yml")["qualify"]
        steps = re.split(r"(?m)(?=^      - )", qualify)
        selectors = {
            "node": "uses: actions/setup-node@",
            "uv": "uses: astral-sh/setup-uv@",
            "llvm": "name: Prepare embedded object inspection tools",
            "native": "name: Prepare Linux native development packages",
        }
        conditions = {}
        for tool, selector in selectors.items():
            step = next(step for step in steps if selector in step)
            conditions[tool] = re.search(r"(?m)^        if: (.+)$", step).group(1)

        selected = {tool: set() for tool in selectors}
        matrix = subprocess.run(
            [sys.executable, str(ROOT / "validation/run.py"), "matrix", "--tier", "release"],
            check=True, capture_output=True, text=True,
        )
        suites = json.loads(matrix.stdout)["include"]
        for suite in suites:
            for tool, condition in conditions.items():
                expression = re.sub(
                    r"matrix\.(\w+)", lambda match: repr(suite.get(match.group(1), "")),
                    condition,
                )
                os_name = "Linux" if suite["runner"].startswith("ubuntu-") else "Other"
                expression = expression.replace("runner.os", repr(os_name))
                expression = expression.replace("&&", "and").replace("||", "or")
                if eval(expression, {"__builtins__": {}}):
                    selected[tool].add(suite["id"])

        # Include indirect npm callers, not only suites whose command starts with npm.
        self.assertEqual(selected["node"], {
            "hopspot-javascript-package", "javascript-browser-package", "javascript-contract",
            "wasm-auto-wifi", "wasm-casework", "wasm-events", "wasm-websocket",
            "flasher-web", "esp32-firmware-check", "shipping-firmware",
            "dependency-audit", "release-contracts",
            "expo-sdk", "expo-notices", "expo-generated",
        })
        self.assertEqual(selected["uv"], {
            suite["id"] for suite in suites if suite["domain"] in {"oracles", "interop"}
        } | {"release-contracts"})
        self.assertEqual(selected["llvm"], {
            "embedded-builds", "esp32-firmware-check", "shipping-firmware",
            "embedded-isa-riscv32imac", "embedded-isa-thumbv7em", "embedded-isa-xtensa-esp32s3",
            "embedded-platform-esp32s3", "embedded-platform-nrf52840",
        })
        self.assertTrue({
            "host-workspaces", "integration-capstones", "sanitizer-address",
            "sanitizer-leak", "sanitizer-thread", "embedded-platform-nrf52840",
        } <= selected["native"])
        for suite in suites:
            if suite["domain"] in {"kani", "fuzz", "oracles"}:
                self.assertNotIn(suite["id"], selected["native"])

    def test_embedded_assurance_collects_complete_miri_before_summarizing(self) -> None:
        for workflow in ("deep-validation.yml", "release-readiness.yml"):
            with self.subTest(workflow=workflow):
                job = self.workflow_jobs(workflow)["embedded-assurance"]
                self.assertLess(
                    job.index("validation/run.py aggregate"),
                    job.index("./tools/prns build embedded assurance summarize"),
                )
                expected = "embedded-miri-full" if workflow == "deep-validation.yml" else "embedded-miri-quick"
                self.assertIn(f"--suite {expected}", job)
                self.assertIn("--proofs validation-artifacts/results", job)
                self.assertIn("dtolnay/rust-toolchain@", job)

    def test_exhaustive_miri_has_an_independent_weekly_and_manual_workflow(self) -> None:
        workflow = (ROOT / ".github/workflows/embedded-miri-deep.yml").read_text()
        self.assertIn('cron: "17 9 * * 1"', workflow)
        self.assertIn('workflow_dispatch:', workflow)
        jobs = self.workflow_jobs("embedded-miri-deep.yml")
        self.assertIn('--tier scheduled --suite embedded-miri-full', jobs["inventory"])
        self.assertIn('--tier scheduled --suite embedded-miri-full', jobs["collect"])
        self.assertIn('if: always()', jobs["collect"])
        release = (ROOT / ".github/workflows/release-readiness.yml").read_text()
        self.assertNotIn('embedded-miri-full', release)
        self.assertNotIn('continue-on-error', workflow)

    def test_deep_validation_rejects_every_unsuccessful_lane(self) -> None:
        aggregate = self.workflow_jobs("deep-validation.yml")["deep-validation"]
        bindings = dict(re.findall(
            r"(?m)^      (\w+): \$\{\{ needs\.([\w-]+)\.result \}\}$", aggregate
        ))
        self.assertEqual(set(bindings.values()), self.needs(aggregate))
        script = textwrap.dedent(aggregate.split("      - run: |\n", 1)[1])
        successful = dict.fromkeys(bindings, "success")
        scenarios = [("all successful", successful, 0)]
        for variable in bindings:
            for status in ("failure", "cancelled", "skipped"):
                scenarios.append((f"{variable}={status}", {**successful, variable: status}, 1))
        for name, results, expected in scenarios:
            with self.subTest(name=name):
                result = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", script],
                    env={**os.environ, **results}, capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, expected, result.stderr)

    def test_feature_aggregate_rejects_every_unsuccessful_lane(self) -> None:
        jobs = self.workflow_jobs("ci.yml")
        aggregate = jobs["feature-configs"]
        lanes = {"feature-core", "feature-tokio", "feature-embassy", "feature-applications"}
        self.assertEqual(self.needs(aggregate), lanes)
        self.assertIn("    if: always()\n", aggregate)
        self.assertTrue(lanes <= jobs.keys())
        for lane in lanes:
            self.assertNotRegex(jobs[lane], r"(?m)^    (?:needs|if):")
        bindings = dict(re.findall(
            r"(?m)^      (\w+): \$\{\{ needs\.([\w-]+)\.result \}\}$", aggregate
        ))
        self.assertEqual(set(bindings.values()), lanes)
        script = textwrap.dedent(aggregate.split("        run: |\n", 1)[1])
        successful = dict.fromkeys(bindings, "success")
        scenarios = [("all successful", successful, 0)]
        for variable in bindings:
            for status in ("failure", "cancelled", "skipped"):
                scenarios.append((f"{variable}={status}", {**successful, variable: status}, 1))
        for name, results, expected in scenarios:
            with self.subTest(name=name):
                result = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", script],
                    env={**os.environ, **results}, capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, expected, result.stderr)
        self.assertIn("- feature-configs\n", jobs["release-critical"])

    def test_sdk_builds_overlap_contracts_but_publication_still_requires_them(self) -> None:
        jobs = self.workflow_jobs("host-sdks.yml")
        self.assertIn("preflight", jobs)
        for job in ("contract", "native", "android", "rust-packages"):
            with self.subTest(job=job):
                self.assertEqual(self.needs(jobs[job]), {"preflight"})
        publishers = {name for name in jobs if name.startswith("publish-")}
        self.assertEqual(publishers, {
            "publish-python", "publish-dotnet", "publish-maven", "publish-crates",
        })
        for name in publishers:
            with self.subTest(job=name):
                self.assertIn("contract", self.needs(jobs[name]))
                condition = jobs[name].split("    needs:", 1)[0]
                # Without status overrides, GitHub requires successful prerequisites.
                self.assertNotRegex(condition, r"\b(?:always|failure|cancelled)\s*\(")

    def test_javascript_browser_runs_independently_but_both_lanes_gate_release(self) -> None:
        jobs = self.workflow_jobs("napi.yml")
        self.assertNotRegex(jobs["javascript-browser"], r"(?m)^    (?:needs|if):")
        self.assertNotIn("actions/download-artifact@", jobs["javascript-browser"])
        self.assertEqual(self.needs(jobs["javascript-native"]), {"napi-build"})
        self.assertIn("bindings-x86_64-unknown-linux-gnu", jobs["javascript-native"])
        aggregate = jobs["javascript-hosts"]
        self.assertEqual(self.needs(aggregate), {"javascript-browser", "javascript-native"})
        self.assertIn("    if: always()\n", aggregate)
        self.assertIn("BROWSER_RESULT: ${{ needs.javascript-browser.result }}", aggregate)
        self.assertIn("NATIVE_RESULT: ${{ needs.javascript-native.result }}", aggregate)
        script = textwrap.dedent(aggregate.split("        run: |\n", 1)[1])
        for browser in ("success", "failure", "cancelled", "skipped"):
            for native in ("success", "failure", "cancelled", "skipped"):
                with self.subTest(browser=browser, native=native):
                    result = subprocess.run(
                        ["bash", "-e", "-o", "pipefail", "-c", script],
                        env={**os.environ, "BROWSER_RESULT": browser, "NATIVE_RESULT": native},
                        capture_output=True, text=True,
                    )
                    expected = 0 if browser == native == "success" else 1
                    self.assertEqual(result.returncode, expected, result.stderr)
        self.assertIn("- javascript-hosts\n", jobs["napi-release-critical"])
        self.assertIn("napi-release-critical", self.needs(jobs["npm-stage"]))
        self.assertEqual(self.needs(jobs["napi-publish"]), {"npm-stage"})


class ReleaseSdkBootstrapTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = (ROOT / ".github/workflows/release-readiness.yml").read_text()

    def test_current_release_workflow_bootstraps_sdk(self) -> None:
        self.assertEqual(contracts.validate_release_sdk_bootstrap(self.workflow), [])

    def test_rejects_missing_selected_sdk_notice_collector(self) -> None:
        workflow = self.workflow.replace("if: matrix.id == 'expo-notices'", "if: false")
        self.assertIn(
            "release-readiness.yml must prepare the selected SDK notice collector before its suite",
            contracts.validate_release_sdk_bootstrap(workflow),
        )

    def test_rejects_running_sdk_suites_with_another_rust_toolchain(self) -> None:
        workflow = self.workflow.replace("      RUSTUP_TOOLCHAIN: 1.96.0\n", "      RUSTUP_TOOLCHAIN: 1.98.1\n")
        self.assertIn(
            "release-readiness.yml must run SDK suites with the reviewed Rust toolchain",
            contracts.validate_release_sdk_bootstrap(workflow),
        )

    def test_rejects_nonexistent_sdk_matrix_group(self) -> None:
        workflow = self.workflow.replace(
            "matrix.id == 'expo-sdk' || matrix.id == 'expo-generated' || matrix.id == 'expo-notices'",
            "matrix.group == 'expo-sdk'",
        )
        self.assertEqual(
            contracts.validate_release_sdk_bootstrap(workflow),
            ["release-readiness.yml must bootstrap all standalone SDK source suite IDs"],
        )

    def test_rejects_missing_or_late_core_contract_build(self) -> None:
        command = "          npm --prefix prns-js run build:code\n"
        for case, workflow in (
            ("missing", self.workflow.replace(command, "")),
            ("after SDK install", self.workflow.replace(command, "").replace(
                "      - uses: astral-sh/setup-uv@", command + "      - uses: astral-sh/setup-uv@"
            )),
        ):
            with self.subTest(case=case):
                self.assertIn(
                    "release-readiness.yml must select the pinned npm, build the core contract, "
                    "then install and patch the Expo SDK dependencies",
                    contracts.validate_release_sdk_bootstrap(workflow),
                )


if __name__ == "__main__":
    unittest.main()
