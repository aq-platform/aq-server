"""Reject duplicate YAML keys in the workflows of the integrated Git tree."""
from pathlib import Path

import yaml


def duplicates(path, node):
    if isinstance(node, yaml.MappingNode):
        seen = set()
        for key, value in node.value:
            if key.value in seen:
                yield f"{path}:{key.start_mark.line + 1}: duplicate workflow key {key.value!r}"
            seen.add(key.value)
            yield from duplicates(path, value)
    elif isinstance(node, yaml.SequenceNode):
        for child in node.value:
            yield from duplicates(path, child)


if __name__ == "__main__":
    directory = Path(__file__).resolve().parents[1] / ".github/workflows"
    errors = []
    for path in sorted(directory.iterdir()):
        if path.suffix in {".yml", ".yaml"}:
            errors.extend(duplicates(path, yaml.compose(path.read_text(), Loader=yaml.BaseLoader)))
    if errors:
        raise SystemExit("\n".join(errors))
