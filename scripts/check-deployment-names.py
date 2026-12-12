#!/usr/bin/env python3
"""Check the exhaustive deployment-name exception inventory, including hidden files."""
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
INVENTORY = ROOT / "docs/operations/deployment-name-inventory.json"
TOKEN = re.compile("ms" + "1", re.IGNORECASE)


def occurrences():
    found = {}
    for path in sorted(ROOT.rglob("*")):
        if not path.is_file() or path == INVENTORY:
            continue
        relative = path.relative_to(ROOT)
        if any(part in {".git", "__pycache__", ".pytest_cache", "target"} for part in relative.parts):
            continue
        try:
            content = path.read_text()
        except (UnicodeError, OSError):
            continue
        lines = [n for n, line in enumerate(content.splitlines(), 1) if TOKEN.search(line)]
        named = bool(TOKEN.search(str(relative)))
        if lines or named:
            found[str(relative)] = {"lines": lines, "filename": named}
    return found


def main():
    expected = json.loads(INVENTORY.read_text())
    actual = occurrences()
    listed = {row["path"]: {"lines": row["lines"], "filename": row["filename"]} for row in expected}
    if len(listed) != len(expected) or any(not row["reason"].strip() for row in expected):
        sys.exit("Every inventory entry must have a unique path and a reason")
    if actual != listed:
        changed = sorted(path for path in actual.keys() | listed.keys() if actual.get(path) != listed.get(path))
        sys.exit("Deployment-name inventory differs: " + ", ".join(changed))
    print(f"Deployment-name inventory OK: {len(actual)} files; every remaining use has a reason")


if __name__ == "__main__":
    main()
