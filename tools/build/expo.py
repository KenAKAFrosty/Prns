#!/usr/bin/env python3
"""Build the Expo SDK's compiled package and native images, and qualify packed consumers."""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SDK = ROOT / "prns-expo"

COMMANDS = {
    "package": ["node", SDK / "scripts/build.mjs"],
    "android": [sys.executable, SDK / "tools/generate.py", "android"],
    "ios": [sys.executable, SDK / "tools/generate.py", "ios"],
    "consumer": ["node", SDK / "tools/detached-consumer.mjs"],
    "apple-test": ["node", SDK / "scripts/test-apple.mjs"],
}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=sorted(COMMANDS))
    options, extra = parser.parse_known_args()
    command = [str(part) for part in (*COMMANDS[options.command], *extra)]
    return subprocess.run(command, cwd=ROOT, check=False).returncode


if __name__ == "__main__":
    raise SystemExit(main())
