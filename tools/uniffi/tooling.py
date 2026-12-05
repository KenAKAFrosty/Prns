"""Pinned UniFFI 0.31.2 binding generation and Swift consumer compilation.

Callers choose the native image crate, its features and the output languages.
Nothing here names a particular crate or writes generated sources into the tree.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

KOTLIN_BINDGEN_VERSION = "uniffi-bindgen 0.31.2"
SWIFT_SUFFIXES = (".swift", ".h", ".modulemap")
SWIFT_MODULE_CACHE = "swift-module-cache"
SWIFT_CONSUMER = "swift-conformance"

_KOTLIN_CHECKSUM_FUNCTION = re.compile(
    r"(?P<header>^private fun uniffiCheckApiChecksums\(lib: IntegrityCheckingUniffiLib\) \{\n)"
    r"(?P<body>.*?)(?P<footer>^\})",
    re.MULTILINE | re.DOTALL,
)
_KOTLIN_CHECKSUM_CHECK = re.compile(
    r"    if \(lib\.(?P<name>uniffi_\w+_checksum_\w+)\(\) != (?P<expected>[0-9]+)\) \{\n"
    r"        throw RuntimeException\(\"UniFFI API checksum mismatch: try cleaning and rebuilding your project\"\)\n"
    r"    \}\n"
)
_KOTLIN_CHECKSUM_DECLARATION = re.compile(
    r"^    external fun (uniffi_\w+_checksum_\w+)\(\n    \): Int$", re.MULTILINE
)
_KOTLIN_CHECKSUM_SYMBOL = re.compile(r"\bexternal fun (uniffi_\w+_checksum_\w+)\(")
_U16_MAX = 0xFFFF


class Language(Enum):
    SWIFT = "swift"
    KOTLIN = "kotlin"


@dataclass(frozen=True)
class BindingRecipe:
    """One native image and the directory each selected language is generated into."""

    manifest: Path
    package: str
    library_name: str
    outputs: Mapping[Language, Path]
    features: tuple[str, ...] = ()
    bindgen_binary: str = "uniffi-bindgen"


def run(*args: object, cwd: Path | None = None, env: Mapping[str, str] | None = None) -> None:
    subprocess.run([str(arg) for arg in args], cwd=cwd, env=env, check=True)


def capture(*args: object, cwd: Path | None = None, env: Mapping[str, str] | None = None) -> str:
    result = subprocess.run(
        [str(arg) for arg in args], cwd=cwd, env=env, check=True, stdout=subprocess.PIPE, text=True
    )
    return result.stdout


def environment(default_target: Path) -> dict[str, str]:
    """Return a build environment that pins Cargo to the selected rustup toolchain.

    An existing `CARGO_TARGET_DIR` is kept; `default_target` is used otherwise.
    """
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_DIR", str(default_target))
    env.setdefault("CARGO_BUILD_JOBS", "4")
    env.setdefault("RUSTUP_TOOLCHAIN", "stable")
    rustc = capture("rustup", "which", "--toolchain", env["RUSTUP_TOOLCHAIN"], "rustc", env=env).strip()
    env["PATH"] = str(Path(rustc).parent) + os.pathsep + env["PATH"]
    if sys.platform == "darwin":
        clang = capture("xcrun", "--find", "clang").strip()
        env.update(
            PATH=str(Path(clang).parent) + os.pathsep + env["PATH"],
            CC=clang,
            CXX=capture("xcrun", "--find", "clang++").strip(),
            AR=capture("xcrun", "--find", "ar").strip(),
            RANLIB=capture("xcrun", "--find", "ranlib").strip(),
            LIBRARY_PATH="",
        )
        for key in ("SDKROOT", "CFLAGS", "CXXFLAGS", "CPPFLAGS"):
            env.pop(key, None)
    return env


def normalize(text: str) -> str:
    return "\n".join(line.rstrip() for line in text.splitlines()).rstrip() + "\n"


def normalize_kotlin_checksums(source: str, version: str) -> str:
    """Backport the UniFFI 0.32.1 Kotlin checksum comparison to 0.31.2 output.

    UniFFI 0.31.2 returns a Rust `u16` checksum through a JNA `Int` and compares
    all 32 bits, which fails on Android ARM64 when the value is sign-extended.
    Upstream fixed this in https://github.com/mozilla/uniffi-rs/pull/2935
    (commit 965691be2dd732853d082b991f3720b1181ad187, released in 0.32.1). Each
    comparison is narrowed with `.toUShort().toInt()`; expected values, exceptions
    and declarations are unchanged. Any other generator version or template is
    rejected, so the backport never applies to output it was not reviewed for.
    Remove it when the pinned generator moves to 0.32.1 or later.
    """
    if version != KOTLIN_BINDGEN_VERSION:
        raise ValueError(f"Kotlin checksum normalization needs reviewed bindgen version: {version!r}")
    functions = list(_KOTLIN_CHECKSUM_FUNCTION.finditer(source))
    if len(functions) != 1:
        raise ValueError("Kotlin checksum function missing or duplicated")
    function = functions[0]
    body = function["body"]
    checks = list(_KOTLIN_CHECKSUM_CHECK.finditer(body))
    declarations = _KOTLIN_CHECKSUM_DECLARATION.findall(source)
    symbols = _KOTLIN_CHECKSUM_SYMBOL.findall(source)
    names = [check["name"] for check in checks]
    if (
        "".join(check[0] for check in checks) != body
        or len(set(names)) != len(names)
        or len(set(declarations)) != len(declarations)
        or set(names) != set(declarations)
        or declarations != symbols
        or any(int(check["expected"]) > _U16_MAX for check in checks)
    ):
        raise ValueError("unreviewed Kotlin checksum template or Int declarations")
    corrected = _KOTLIN_CHECKSUM_CHECK.sub(
        lambda check: check[0].replace(
            f"lib.{check['name']}()", f"lib.{check['name']}().toUShort().toInt()", 1
        ),
        body,
    )
    return source[: function.start("body")] + corrected + source[function.end("body") :]


def native_artifacts(target: Path, recipe: BindingRecipe) -> tuple[Path, Path]:
    """Return the built dynamic library and bindgen executable for this host."""
    debug = target / "debug"
    if sys.platform == "win32":
        return debug / f"{recipe.library_name}.dll", debug / f"{recipe.bindgen_binary}.exe"
    suffix = "dylib" if sys.platform == "darwin" else "so"
    return debug / f"lib{recipe.library_name}.{suffix}", debug / recipe.bindgen_binary


def generated_files(recipe: BindingRecipe, env: Mapping[str, str]) -> dict[Path, str]:
    """Build the image and return generated sources keyed by destination path.

    Nothing is written to the destinations; callers decide what to do with them.
    """
    if not recipe.outputs:
        raise ValueError("binding recipe must select at least one output language")
    command: list[object] = [
        "cargo", "build", "--locked", "--manifest-path", recipe.manifest,
        "-p", recipe.package, "--lib", "--bin", recipe.bindgen_binary,
    ]
    if recipe.features:
        command.extend(["--features", ",".join(recipe.features)])
    run(*command, cwd=recipe.manifest.parent, env=env)
    target = Path(env["CARGO_TARGET_DIR"]).resolve()
    library, bindgen = native_artifacts(target, recipe)
    kotlin_version = ""
    if Language.KOTLIN in recipe.outputs:
        kotlin_version = capture(bindgen, "--version", cwd=recipe.manifest.parent, env=env).strip()
        if kotlin_version != KOTLIN_BINDGEN_VERSION:
            raise ValueError(
                f"Kotlin generation requires reviewed {KOTLIN_BINDGEN_VERSION}; got {kotlin_version!r}"
            )
    with tempfile.TemporaryDirectory(prefix="prns-generated-", dir=target) as temporary:
        native = Path(temporary) / "native"
        language_args = [
            argument for language in recipe.outputs for argument in ("--language", language.value)
        ]
        run(
            bindgen, "generate", "--library", library, *language_args,
            "--no-format", "--out-dir", native,
            cwd=recipe.manifest.parent, env=env,
        )
        files: dict[Path, str] = {}
        swift = recipe.outputs.get(Language.SWIFT)
        if swift is not None:
            for file in native.iterdir():
                if file.is_file() and file.suffix in SWIFT_SUFFIXES:
                    files[swift / file.name] = normalize(file.read_text())
        kotlin = recipe.outputs.get(Language.KOTLIN)
        if kotlin is not None:
            for file in native.rglob("*.kt"):
                files[kotlin / file.relative_to(native)] = normalize_kotlin_checksums(
                    normalize(file.read_text()), kotlin_version
                )
        return files


def compile_swift_consumer(
    *,
    generated_sources: Iterable[Path],
    module_maps: Iterable[Path],
    module_name: str,
    native_library: Path,
    fixture: Path,
    output_dir: Path,
    env: Mapping[str, str],
) -> Path:
    """Compile all generated namespaces into one Swift module, then a consumer against it.

    Returns the consumer executable without running it. The Swift module cache is
    kept under `CARGO_TARGET_DIR` (or `output_dir`) instead of the user's home.
    """
    sources, maps = tuple(generated_sources), tuple(module_maps)
    if not sources or not maps:
        raise ValueError("Swift compilation requires generated sources and module maps")
    module_library = output_dir / f"lib{module_name}.dylib"
    module_cache = Path(env.get("CARGO_TARGET_DIR", output_dir)).expanduser().resolve() / SWIFT_MODULE_CACHE
    module_args: list[object] = ["-module-cache-path", module_cache]
    for parent in dict.fromkeys(path.parent for path in maps):
        module_args.extend(("-I", parent))
    for module_map in maps:
        module_args.extend(("-Xcc", f"-fmodule-map-file={module_map}"))
    run(
        "xcrun", "swiftc", "-parse-as-library", "-emit-library", "-emit-module",
        "-module-name", module_name,
        "-emit-module-path", output_dir / f"{module_name}.swiftmodule",
        *module_args, native_library, "-Xlinker", "-rpath", "-Xlinker", native_library.parent,
        *sources, "-o", module_library,
        cwd=output_dir, env=env,
    )
    executable = output_dir / SWIFT_CONSUMER
    run(
        "xcrun", "swiftc", "-parse-as-library", "-I", output_dir, *module_args,
        module_library, "-Xlinker", "-rpath", "-Xlinker", output_dir,
        fixture, "-o", executable,
        cwd=output_dir, env=env,
    )
    return executable
