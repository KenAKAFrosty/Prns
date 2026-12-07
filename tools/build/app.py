#!/usr/bin/env python3
"""Build the PRNS Chat native image and run its Apple-only checks."""

from __future__ import annotations

import argparse
import platform
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BINDINGS = ROOT / "applications/tools/native-bindings"
PLATFORM = ROOT / "applications/prns/platform"
APPLE_TESTS = PLATFORM / "tests/apple"


def apple_test(extra: list[str]) -> int:
    """Compile and run each `tests/apple/<Name>Tests.swift` with `ios/<Name>.swift`."""
    if platform.system() != "Darwin":
        print("The app platform's Swift tests require macOS.", file=sys.stderr)
        return 2
    tests = sorted(APPLE_TESTS.glob("*Tests.swift"))
    if not tests:
        print(f"No Swift platform tests under {APPLE_TESTS.relative_to(ROOT)}.", file=sys.stderr)
        return 1
    target = f"{'arm64' if platform.machine() == 'arm64' else 'x86_64'}-apple-macos14.0"
    with tempfile.TemporaryDirectory(prefix="prns-app-platform-tests-") as temporary:
        for test in tests:
            name = test.name.removesuffix("Tests.swift")
            source = PLATFORM / "ios" / f"{name}.swift"
            if not source.is_file():
                print(f"{test.relative_to(ROOT)} has no subject {source.relative_to(ROOT)}.", file=sys.stderr)
                return 1
            executable = Path(temporary) / name
            subprocess.run(["xcrun", "swiftc", "-warnings-as-errors", "-target", target,
                            str(source), str(test), "-o", str(executable)], check=True)
            subprocess.run([str(executable)], check=True, timeout=60)
    return 0


COMMANDS = {
    "ios": [sys.executable, BINDINGS / "generate.py", "ios"],
    "android": [sys.executable, BINDINGS / "generate.py", "android"],
    "image-test": [sys.executable, BINDINGS / "check_image.py"],
}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=sorted([*COMMANDS, "apple-test"]))
    options, extra = parser.parse_known_args()
    try:
        if options.command == "apple-test":
            return apple_test(extra)
        command = [str(part) for part in (*COMMANDS[options.command], *extra)]
        return subprocess.run(command, cwd=ROOT, check=False).returncode
    except subprocess.CalledProcessError as error:
        return error.returncode or 1


if __name__ == "__main__":
    raise SystemExit(main())
