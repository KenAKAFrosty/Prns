#!/usr/bin/env python3
"""Generate and verify the Expo SDK (`prns-expo/`) sources."""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SDK = ROOT / "prns-expo"


def run(*command: str | Path) -> None:
    subprocess.run([str(part) for part in command], cwd=ROOT, check=True)


def verify() -> None:
    """Every check that needs neither Rust compilation nor a mobile toolchain."""
    run("npm", "--prefix", SDK, "run", "typecheck")
    run("node", SDK / "scripts/build.mjs")
    run("npm", "--prefix", SDK, "test")
    run(sys.executable, "-m", "unittest", "discover", "-s", SDK / "tools", "-p", "test_*.py")
    run(sys.executable, ROOT / "tools/uniffi/react_native.py", "check")
    run(sys.executable, SDK / "tools/package_notices.py", "--check-inputs")
    run("npm", "pack", SDK, "--dry-run", "--ignore-scripts")


COMMANDS = {
    "generate": lambda extra: run(sys.executable, SDK / "tools/generate.py", "generate", *extra),
    "check": lambda extra: run(sys.executable, SDK / "tools/generate.py", "generate", "--check", *extra),
    "verify": lambda extra: verify(),
    "notices": lambda extra: run(sys.executable, SDK / "tools/package_notices.py", "--write", *extra),
    "notices-check": lambda extra: run(sys.executable, SDK / "tools/package_notices.py", *extra),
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
