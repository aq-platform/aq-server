#!/usr/bin/env python3
"""Catch integration test entry points that Cargo silently skips."""
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def unbuilt_targets():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"],
        cwd=ROOT,
    ))
    members = set(metadata["workspace_members"])
    for package in metadata["packages"]:
        if package["id"] not in members:
            continue
        tests = Path(package["manifest_path"]).parent / "tests"
        declared = {
            Path(target["src_path"]).resolve()
            for target in package["targets"] if "test" in target["kind"]
        }
        for path in sorted([*tests.glob("*.rs"), *tests.glob("*/main.rs")]):
            if path.resolve() not in declared:
                yield path.relative_to(ROOT)


if __name__ == "__main__":
    missing = list(unbuilt_targets())
    for path in missing:
        print(f"{path} has no Cargo test target. Declare it or move its tests "
              "to a module in an existing target.", file=sys.stderr)
    if missing:
        sys.exit(1)
    print("All integration test entry points have Cargo targets.")
