#!/usr/bin/env python3
"""Compile every generated Swift namespace into one module and run the app image through it."""
from pathlib import Path
import subprocess
import sys
import tempfile

import generate

TIMEOUT_SECONDS = 60


def main():
    if sys.platform != 'darwin':
        raise SystemExit('the Swift image check needs macOS and the Xcode command-line tools')
    env = generate.tooling.environment(generate.APPLICATIONS / 'target')
    target = Path(env['CARGO_TARGET_DIR']).resolve()
    target.mkdir(parents=True, exist_ok=True)
    provider = generate.sdk.image_provider(generate.IMAGE)
    with tempfile.TemporaryDirectory(prefix='app-image-swift-', dir=target) as temporary:
        output = Path(temporary)
        recipe = generate.recipe(provider, {generate.tooling.Language.SWIFT: output})
        for path, content in generate.tooling.generated_files(recipe, env).items():
            path.write_text(content)
        executable = generate.tooling.compile_swift_consumer(
            generated_sources=sorted(output.glob('*.swift')),
            module_maps=sorted(output.glob('*.modulemap')), module_name='PrnsChatAppImage',
            native_library=target / f"debug/lib{provider['libraryName']}.dylib",
            fixture=generate.HERE / 'image_conformance.swift', output_dir=output, env=env)
        subprocess.run([str(executable), str(generate.app_api_version())],
                       env=env, check=True, timeout=TIMEOUT_SECONDS)


if __name__ == '__main__':
    main()
