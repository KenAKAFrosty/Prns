#!/usr/bin/env python3
"""Audit every production npm graph shipped by a PRNS release.

Covers prns-wasm, the website, and the Expo SDK's npm runtime peers. The Expo
example app under prns-expo/example is a development fixture that is never
distributed, so its lockfile is not a release graph.
"""

import json
from pathlib import Path
import sys

from npm_lockfile import has_registry_integrity, reviewed_mobile_runtime_license, verify_development_packages


repo = Path(__file__).resolve().parents[2]
root = repo / "prns-wasm"
package = json.loads((root / "package.json").read_text(encoding="utf-8"))
lock = json.loads((root / "package-lock.json").read_text(encoding="utf-8"))

if package.get("dependencies"):
    print("prns-wasm package.json must not declare production dependencies", file=sys.stderr)
    raise SystemExit(1)
if package.get("devDependencies") != {"typescript": "^5.9.3"}:
    print("TypeScript must remain the sole non-shipped npm development tool", file=sys.stderr)
    raise SystemExit(1)

root_lock = lock.get("packages", {}).get("", {})
if root_lock.get("dependencies"):
    print("prns-wasm lockfile resolved production dependencies", file=sys.stderr)
    raise SystemExit(1)
for path, metadata in lock.get("packages", {}).items():
    if path and not metadata.get("dev", False):
        print(f"non-development npm package entered production resolution: {path}", file=sys.stderr)
        raise SystemExit(1)

print("prns-wasm npm production resolution is empty; TypeScript is non-shipped tooling")

site = repo / "docs" / "website"
site_package = json.loads((site / "package.json").read_text(encoding="utf-8"))
site_lock = json.loads((site / "package-lock.json").read_text(encoding="utf-8"))
expected_dependencies = {"esptool-js": "0.6.0", "spark-md5": "3.0.2"}
expected_dev = {
    "@axe-core/playwright": "4.12.1",
    "@playwright/test": "1.61.1",
    "@tailwindcss/cli": "4.3.3",
    "esbuild": "0.28.1",
    "tailwindcss": "4.3.3",
}
if site_package.get("dependencies") != expected_dependencies:
    print("website production dependencies must remain exact-pinned esptool-js/spark-md5", file=sys.stderr)
    raise SystemExit(1)
if site_package.get("devDependencies") != expected_dev:
    print("website JavaScript build tools must remain exact-pinned", file=sys.stderr)
    raise SystemExit(1)

expected_production = {
    "node_modules/atob-lite": ("2.0.0", "MIT"),
    "node_modules/esptool-js": ("0.6.0", "Apache-2.0"),
    "node_modules/pako": ("2.2.0", "(MIT AND Zlib)"),
    "node_modules/spark-md5": ("3.0.2", "(WTFPL OR MIT)"),
    "node_modules/tslib": ("2.8.1", "0BSD"),
}
actual_production = {
    path: (metadata.get("version"), metadata.get("license"))
    for path, metadata in site_lock.get("packages", {}).items()
    if path and not metadata.get("dev", False)
}
if actual_production != expected_production:
    print(f"website production npm closure drifted: {actual_production!r}", file=sys.stderr)
    raise SystemExit(1)
root_lock = site_lock.get("packages", {}).get("", {})
if root_lock.get("dependencies") != expected_dependencies or root_lock.get("devDependencies") != expected_dev:
    print("website lockfile root disagrees with package.json exact pins", file=sys.stderr)
    raise SystemExit(1)

test_only = {
    "node_modules/@axe-core/playwright": ("4.12.1", "MPL-2.0"),
    "node_modules/@playwright/test": ("1.61.1", "Apache-2.0"),
    "node_modules/axe-core": ("4.12.1", "MPL-2.0"),
    "node_modules/playwright": ("1.61.1", "Apache-2.0"),
    "node_modules/playwright-core": ("1.61.1", "Apache-2.0"),
}
for path, expected in test_only.items():
    metadata = site_lock.get("packages", {}).get(path, {})
    actual = (metadata.get("version"), metadata.get("license"))
    if actual != expected or metadata.get("dev") is not True:
        print(f"browser/accessibility test dependency drifted or became shipped: {path}", file=sys.stderr)
        raise SystemExit(1)

allowed_test_tool_licenses = {
    "0BSD",
    "Apache-2.0",
    "BSD-3-Clause",
    "ISC",
    "MIT",
    "MPL-2.0",
}
try:
    verify_development_packages(site_lock.get("packages", {}), allowed_test_tool_licenses)
except ValueError as error:
    print(error, file=sys.stderr)
    raise SystemExit(1) from error

for source in (site / "src", site / "web-flasher"):
    for path in source.rglob("*"):
        if path.is_file() and path.suffix in {".rs", ".js", ".mjs", ".html", ".css"}:
            text = path.read_text(encoding="utf-8")
            if "unpkg.com" in text or "esp-web-tools" in text or "esp-web-install-button" in text:
                print(f"legacy web flasher/CDN reference remains in {path.relative_to(repo)}", file=sys.stderr)
                raise SystemExit(1)

for source in (site / "src", site / "web-flasher" / "src"):
    for path in source.rglob("*"):
        if not path.is_file() or path.suffix not in {".rs", ".js", ".mjs", ".html", ".css"}:
            continue
        text = path.read_text(encoding="utf-8").lower()
        if "playwright" in text or "axe-core" in text:
            print(
                f"browser/accessibility test tooling entered production source: {path.relative_to(repo)}",
                file=sys.stderr,
            )
            raise SystemExit(1)

print(
    "website npm graph is exact-pinned; browser/accessibility tools remain dev-only with "
    "reviewed licenses, registry sources, and lockfile integrity"
)

# The Expo SDK declares no npm dependencies; apps install its peers. Of those,
# only the UniFFI runtime is chosen by PRNS, pinned to exact reviewed archives.
# deny.toml governs Rust crates and does not approve these MPL-2.0 npm archives.
sdk = repo / "prns-expo"
sdk_package = json.loads((sdk / "package.json").read_text(encoding="utf-8"))
sdk_lock = json.loads((sdk / "package-lock.json").read_text(encoding="utf-8"))
if sdk_package.get("dependencies"):
    print("prns-expo must not declare npm dependencies; apps install its peers", file=sys.stderr)
    raise SystemExit(1)
runtime_peers = {
    name: version for name, version in sdk_package.get("peerDependencies", {}).items()
    if name.startswith("@ubjs/")
}
if runtime_peers != {"@ubjs/core": "0.31.0-6", "@ubjs/react-native": "0.31.0-6"}:
    print(f"Expo SDK UniFFI runtime peers drifted: {runtime_peers!r}", file=sys.stderr)
    raise SystemExit(1)
sdk_packages = sdk_lock.get("packages", {})
for name in runtime_peers:
    metadata = sdk_packages.get(f"node_modules/{name}", {})
    if not reviewed_mobile_runtime_license(
        name, metadata.get("version", ""), metadata.get("license", ""),
        metadata.get("integrity", ""), metadata.get("resolved", ""),
    ):
        print(f"Expo SDK runtime peer is not the reviewed archive: {name}", file=sys.stderr)
        raise SystemExit(1)
for path, metadata in sdk_packages.items():
    if (path.startswith("node_modules/") and not metadata.get("link") and not metadata.get("inBundle")
            and not has_registry_integrity(metadata)):
        print(f"Expo SDK lockfile entry lacks registry source/integrity: {path}", file=sys.stderr)
        raise SystemExit(1)

print("Expo SDK declares no npm dependencies; its UniFFI runtime peers are the reviewed MPL-2.0 archives")
