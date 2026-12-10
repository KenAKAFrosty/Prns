#!/usr/bin/env python3
"""Generate the app's native license texts and corresponding-source instructions.

The Rust notices come from cargo-about over the locked `prns-chat-app` graph for
each supported mobile target; the UniFFI runtime section comes from
`tools/uniffi/runtime_notices.py`. Run with cargo-about 0.9.1 installed.

    native_notices.py --write   regenerate applications/prns/app/assets/licenses/native-sources.txt
    native_notices.py           check the committed file
"""
import argparse
import importlib.util
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[3]
MANIFEST = 'applications/prns/chat-app/Cargo.toml'
ASSET = Path('applications/prns/app/assets/licenses/native-sources.txt')
sys.path.insert(0, str(ROOT / 'tools/uniffi'))
import runtime_notices  # noqa: E402

SPEC = importlib.util.spec_from_file_location('app_notice_generator',
                                              ROOT / 'tools/repo/generate-third-party-notices.py')
notice_generator = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(notice_generator)


def render() -> bytes:
    runtime = runtime_notices.evidence()
    runtime_notices.verify_policy(runtime)
    graphs = [(f'PRNS Chat {target}', MANIFEST, target) for target in runtime['source']['targets']]
    _, notices = notice_generator.collect_rust_notices(graphs, {name: () for name, _, _ in graphs})
    lines = ['PRNS Chat native libraries and corresponding sources', '',
             'These notices cover the selected chat image for the supported Apple and Android targets.',
             *runtime_notices.declaration_lines(runtime), '',
             *notice_generator.license_text_lines(notices)]
    return ('\n'.join(lines).rstrip() + '\n').encode('utf-8')


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--write', action='store_true')
    args = parser.parse_args()
    expected = render()
    path = ROOT / ASSET
    if args.write:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(expected)
    elif not path.is_file() or path.read_bytes() != expected:
        raise ValueError(f'{ASSET} differs from the selected image; '
                         'regenerate with ./tools/prns run repo.app.licenses.generate')
    print(('Wrote' if args.write else 'Verified') + f' {ASSET}')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, RuntimeError) as error:
        raise SystemExit(f'App native notices: {error}')
