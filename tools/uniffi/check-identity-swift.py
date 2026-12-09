#!/usr/bin/env python3
"""Build the identity UniFFI image, generate Swift, and run its Swift consumer test."""

from __future__ import annotations

import argparse
import json
import platform
import re
import subprocess
import sys
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

try:
    import tooling
except ModuleNotFoundError:
    from tools.uniffi import tooling

ROOT = Path(__file__).resolve().parents[2]
BINDINGS = ROOT / "prns-identities" / "bindings" / "uniffi"
IMAGE = BINDINGS / "image"
FIXTURES = BINDINGS / "tests"
IMAGE_PACKAGE = "prns-identities-uniffi-image"
IMAGE_LIBRARY = "prns_identity_keys"
NATIVE_PACKAGE = "prns-identities"
CONTACT_CARD_PACKAGE = "prns-contact-card"
BINDGEN_FEATURE = "uniffi-bindgen"
CATALOG_FEATURE = "catalog"
CONTACT_CARD_FEATURE = "contact-card"
CATALOG_ONLY_NATIVE_FEATURES = frozenset({"owner", "uniffi-bindings"})
EXECUTOR_PACKAGE = "tokio"
EXECUTOR_FEATURES = frozenset({"sync"})
CONSUMER_TIMEOUT_SECONDS = 60

IMAGE_PREFIX = "uniffi_prns_identities_uniffi_fn_"
NATIVE_PREFIX = "uniffi_prns_identities_fn_"
CONTACT_CARD_PREFIX = "uniffi_prns_contact_card_fn_func_"

KEY_EXPORTS = (
    "constructor_keyowner_create_new",
    "constructor_keyowner_open_existing",
    "constructor_keyowner_recover_creation",
    "method_keyowner_identity_hash",
    "method_keyowner_lease",
    "method_keylease_identity_hash",
)
KEY_CARD_EXPORTS = ("method_keylease_contact_card",)
CONTACT_CARD_EXPORTS = (
    "verify_contact_card",
    "service_name_hash",
    "encode_contact_card_uri",
    "decode_contact_card_uri",
)
CATALOG_IMAGE_EXPORTS = (
    "constructor_identitycatalogowner_create_new",
    "constructor_identitycatalogowner_open_existing",
    "method_identitycatalogowner_client",
    "method_identitycatalogowner_shutdown",
    "method_identitycatalogclose_wait",
    "method_keylease_import_key",
)
CATALOG_CLIENT_EXPORTS = (
    "identities",
    "operations",
    "find_reserved",
    "cancel_reserved",
    "prune_completed",
    "creation_scope",
    "create_or_recover",
    "abandon_creation",
    "retire_creations",
    "reserve",
    "operation",
    "identity",
)
IDENTITY_CLIENT_EXPORTS = (
    "reference",
    "snapshot",
    "prepare",
    "begin",
    "apply_stop",
    "recover",
    "update_metadata",
)
ANNOUNCE_CLIENT_EXPORTS = ("settings", "set_settings", "announce")
IDENTITY_CLIENT_CARD_EXPORTS = ("contact_card",)
EXPORT_SYMBOL = re.compile(r"\b(uniffi_\w+_fn_(?:constructor|method|func)_\w+)\s*\(")


@dataclass(frozen=True)
class Profile:
    """The optional image features under test, mirroring the command-line flags."""

    catalog: bool
    contact_card: bool

    def features(self) -> tuple[str, ...]:
        return (
            *((CATALOG_FEATURE,) if self.catalog else ()),
            *((CONTACT_CARD_FEATURE,) if self.contact_card else ()),
        )

    def module_name(self) -> str:
        return "PrnsIdentityCatalog" if self.catalog else "PrnsIdentityKeys"


def parse_profile(argv: Sequence[str] | None = None) -> Profile:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--catalog", action="store_true", help="include the identity catalog API")
    parser.add_argument("--contact-card", action="store_true", help="include contact-card issuance")
    arguments = parser.parse_args(argv)
    return Profile(catalog=arguments.catalog, contact_card=arguments.contact_card)


def expected_exports(profile: Profile) -> frozenset[str]:
    """Return the exported UniFFI function symbols the generated C header must declare."""
    names = {IMAGE_PREFIX + name for name in KEY_EXPORTS}
    if profile.contact_card:
        names.update(IMAGE_PREFIX + name for name in KEY_CARD_EXPORTS)
        names.update(CONTACT_CARD_PREFIX + name for name in CONTACT_CARD_EXPORTS)
    if profile.catalog:
        names.update(IMAGE_PREFIX + name for name in CATALOG_IMAGE_EXPORTS)
        names.update(NATIVE_PREFIX + "method_identitycatalogclient_" + name for name in CATALOG_CLIENT_EXPORTS)
        names.update(NATIVE_PREFIX + "method_identityclient_" + name for name in IDENTITY_CLIENT_EXPORTS)
        names.update(NATIVE_PREFIX + "method_identityannounceclient_" + name for name in ANNOUNCE_CLIENT_EXPORTS)
        if profile.contact_card:
            names.update(NATIVE_PREFIX + "method_identityclient_" + name for name in IDENTITY_CLIENT_CARD_EXPORTS)
    return frozenset(names)


def check_exports(header: str, profile: Profile) -> None:
    expected = expected_exports(profile)
    actual = set(EXPORT_SYMBOL.findall(header))
    if actual != expected:
        raise ValueError(
            "identity binding exports changed: "
            f"missing={sorted(expected - actual)}, extra={sorted(actual - expected)}"
        )


def host_target() -> str:
    return "aarch64-apple-darwin" if platform.machine() == "arm64" else "x86_64-apple-darwin"


def check_dependencies(env: Mapping[str, str], profile: Profile) -> None:
    """Reject dependencies the selected profile must not compile into the image."""
    command: list[object] = [
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--manifest-path", IMAGE / "Cargo.toml", "--filter-platform", host_target(),
    ]
    if profile.features():
        command.extend(["--features", ",".join(profile.features())])
    metadata = json.loads(tooling.capture(*command, env=env))
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    image = next(identifier for identifier, package in packages.items() if package["name"] == IMAGE_PACKAGE)
    pending, selected = [image], set()
    while pending:
        identifier = pending.pop()
        if identifier not in selected:
            selected.add(identifier)
            pending.extend(dependency["pkg"] for dependency in nodes[identifier]["deps"])
    features = {packages[identifier]["name"]: set(nodes[identifier]["features"]) for identifier in selected}
    if not profile.catalog and EXECUTOR_PACKAGE in features:
        raise ValueError("the key-only identity image must not depend on tokio")
    native = features.get(NATIVE_PACKAGE, set())
    if not profile.catalog and native & CATALOG_ONLY_NATIVE_FEATURES:
        raise ValueError(f"the key-only identity image enabled catalog features: {sorted(native)}")
    if (CONTACT_CARD_PACKAGE in features) != profile.contact_card:
        raise ValueError("the contact-card codec selection differs from the requested profile")
    executor = features.get(EXECUTOR_PACKAGE)
    if executor is not None and executor != EXECUTOR_FEATURES:
        raise ValueError(f"the identity image enabled tokio features beyond sync: {sorted(executor)}")


def consumer_fixture(profile: Profile, output: Path) -> Path:
    if not profile.contact_card:
        return FIXTURES / ("catalog_conformance.swift" if profile.catalog else "swift_conformance.swift")
    body = FIXTURES / ("catalog_card_conformance.swift" if profile.catalog else "key_card_conformance.swift")
    fixture = output / "contact_card_consumer.swift"
    fixture.write_text((FIXTURES / "contact_card_checks.swift").read_text() + "\n" + body.read_text())
    return fixture


def main(argv: Sequence[str] | None = None) -> int:
    profile = parse_profile(argv)
    if sys.platform != "darwin":
        print("the identity Swift consumer check requires macOS and Xcode command-line tools", file=sys.stderr)
        return 1
    env = tooling.environment(ROOT / "target")
    target = Path(env["CARGO_TARGET_DIR"])
    if not target.is_absolute():
        target = ROOT / target
    env["CARGO_TARGET_DIR"] = str(target)
    target.mkdir(parents=True, exist_ok=True)
    check_dependencies(env, profile)
    with tempfile.TemporaryDirectory(prefix="identity-swift-", dir=target) as temporary:
        output = Path(temporary)
        recipe = tooling.BindingRecipe(
            manifest=IMAGE / "Cargo.toml",
            package=IMAGE_PACKAGE,
            library_name=IMAGE_LIBRARY,
            outputs={tooling.Language.SWIFT: output},
            features=(BINDGEN_FEATURE, *profile.features()),
        )
        for path, content in tooling.generated_files(recipe, env).items():
            path.write_text(content)
        check_exports("\n".join(path.read_text() for path in output.glob("*.h")), profile)
        generated_sources = sorted(output.glob("*.swift"))
        fixture = consumer_fixture(profile, output)
        executable = tooling.compile_swift_consumer(
            generated_sources=generated_sources,
            module_maps=sorted(output.glob("*.modulemap")),
            module_name=profile.module_name(),
            native_library=target / "debug" / f"lib{IMAGE_LIBRARY}.dylib",
            fixture=fixture,
            output_dir=output,
            env=env,
        )
        subprocess.run([str(executable)], env=env, check=True, timeout=CONSUMER_TIMEOUT_SECONDS)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
