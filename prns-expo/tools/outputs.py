"""Generated-output ownership for an SDK package, declared by its outputs.json."""
import json
from pathlib import Path


def ownership(root, manifest):
    """Load reviewed output scopes, rejecting escapes and symlinked parents."""
    document = json.loads(manifest.read_text())
    if document.get('schemaVersion') != 1:
        raise ValueError('unsupported generated-output ownership version')
    root = root.resolve()

    def paths(key):
        result = []
        for value in document[key]:
            relative = Path(value)
            if relative.is_absolute() or not relative.parts or any(
                    part in ('', '.', '..') for part in value.split('/')):
                raise ValueError(f'invalid generated-output path: {value}')
            path = root / relative
            if any(part.is_symlink() for part in (path, *path.parents) if part != root):
                raise ValueError(f'symlink in generated-output path: {value}')
            if not path.resolve().is_relative_to(root):
                raise ValueError(f'generated-output path escapes ownership root: {value}')
            result.append(path)
        return result

    directories, singles = paths('directories'), paths('files')
    scaffolding = paths('scaffolding')
    if len(set(directories + singles + scaffolding)) != len(directories + singles + scaffolding):
        raise ValueError('generated-output ownership paths must be unique')
    if any(first != second and first.is_relative_to(second)
           for first in directories for second in directories):
        raise ValueError('generated-output directories must not overlap')
    if any(path.is_relative_to(directory) for path in singles + scaffolding for directory in directories):
        raise ValueError('individual files and scaffolding must be outside generated directories')
    return directories, singles


def synchronize_outputs(files, check, root, manifest):
    """Compare the complete owned output set; remove obsolete owned files only."""
    directories, singles = ownership(root, manifest)
    root = root.resolve()
    expected = set(files)
    for path in expected:
        if not path.is_absolute() or path != path.resolve():
            raise ValueError(f'generated output must be an absolute, non-symlink path: {path}')
        if path not in singles and not any(path.is_relative_to(directory) for directory in directories):
            raise ValueError(f'generator produced an unowned path: {path}')
        if any(part.is_symlink() for part in (path, *path.parents) if part != root):
            raise ValueError(f'symlink in generated output: {path}')
    if not set(singles).issubset(expected):
        raise ValueError('generator omitted an individually owned output')
    if any(not any(path.is_relative_to(directory) for path in expected) for directory in directories):
        raise ValueError('generator omitted an owned output directory')
    existing = existing_outputs(directories, singles)
    obsolete = existing - expected
    changed = {path for path, content in files.items()
               if not path.exists() or path.read_text() != content}
    if check and (changed or obsolete):
        details = [str(path.relative_to(root)) for path in sorted(changed)]
        details += [f'{path.relative_to(root)} (obsolete)' for path in sorted(obsolete)]
        raise ValueError('generated bindings differ; regenerate the selected binding recipe:\n' + '\n'.join(details))
    if not check:
        for path in sorted(obsolete):
            path.unlink()
        for path in sorted(changed):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(files[path])


def existing_outputs(directories, singles):
    existing = {path for path in singles if path.exists()}
    for directory in directories:
        if directory.exists() and not directory.is_dir():
            raise ValueError(f'generated output directory is not a directory: {directory}')
        for path in directory.rglob('*'):
            if path.is_symlink():
                raise ValueError(f'symlink in generated output directory: {path}')
            if path.is_file():
                existing.add(path)
    return existing
