#!/usr/bin/env python3
"""Generate and verify the PRNS Chat app (`applications/`) sources, tests and notices."""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
APPLICATIONS = ROOT / "applications"
MANIFEST = APPLICATIONS / "Cargo.toml"
BINDINGS = APPLICATIONS / "tools/native-bindings"
LICENSES = APPLICATIONS / "tools/licenses"


def run(*command: str | Path) -> None:
    subprocess.run([str(part) for part in command], cwd=ROOT, check=True)


def python_test_directories() -> list[Path]:
    """Each applications/tools directory with tests is discovered on its own (no packages)."""
    return sorted({path.parent for path in (APPLICATIONS / "tools").glob("*/test_*.py")})


def verify(extra: list[str]) -> None:
    """Type-check and test the app's TypeScript, and test its Python tooling."""
    run("npm", "--prefix", APPLICATIONS, "run", "typecheck")
    run("npm", "--prefix", APPLICATIONS, "test")
    for directory in python_test_directories():
        run(sys.executable, "-m", "unittest", "discover", "-s", directory, "-p", "test_*.py")


def rust_test(extra: list[str]) -> None:
    run("cargo", "test", "--locked", "--manifest-path", MANIFEST, "--workspace",
        "--all-targets", "--all-features", *extra)


def rust_lint(extra: list[str]) -> None:
    run("cargo", "fmt", "--manifest-path", MANIFEST, "--package", "prns-chat-app", "--", "--check")
    run("cargo", "clippy", "--locked", "--manifest-path", MANIFEST, "--workspace",
        "--all-targets", "--all-features", *extra, "--", "-D", "warnings")


def licenses_generate(extra: list[str]) -> None:
    parser = argparse.ArgumentParser(prog="repo.app.licenses.generate")
    parser.add_argument("--inventory", action="store_true",
                        help="first rewrite the shipped-package allowlist from fresh production exports")
    options = parser.parse_args(extra)
    if options.inventory:
        run(sys.executable, LICENSES / "npm_inventory.py", "--write")
    run(sys.executable, LICENSES / "npm_notices.py", "--write")
    run(sys.executable, LICENSES / "maven_notices.py", "--write-notices")
    run(sys.executable, LICENSES / "native_notices.py", "--write")


def licenses_check(extra: list[str]) -> None:
    run(sys.executable, LICENSES / "maven_notices.py", "--check-notices")
    run(sys.executable, LICENSES / "npm_notices.py", "--check")
    run(sys.executable, LICENSES / "native_notices.py")
    run(sys.executable, LICENSES / "npm_closure.py", "advisories")


def inventory(extra: list[str]) -> None:
    run(sys.executable, LICENSES / "npm_inventory.py", *(extra or ["--check"]))


COMMANDS = {
    "generate": lambda extra: run(sys.executable, BINDINGS / "generate.py", "generate", *extra),
    "check": lambda extra: run(sys.executable, BINDINGS / "generate.py", "generate", "--check", *extra),
    "verify": verify,
    "rust-test": rust_test,
    "rust-lint": rust_lint,
    "licenses-generate": licenses_generate,
    "licenses-check": licenses_check,
    "inventory": inventory,
}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=sorted(COMMANDS))
    options, extra = parser.parse_known_args()
    try:
        COMMANDS[options.command](extra)
    except subprocess.CalledProcessError as error:
        return error.returncode or 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
