#!/usr/bin/env python3
"""Keep the host-adapter compatibility feature inert and the image label exact.

`supervisor_full_access` was retired (PR #1018), but the host-owned release
adapter still compares both images' `io.agent-q.supervisor-features` label with
a fixed string that names it. The repository therefore keeps the flag as a
Cargo feature that gates nothing, and server-image.yml keeps the label string
(docs/operations/automated-deploy.md#compatibility-feature-label).

This check fails when:
- any Rust source mentions a compatibility feature (no `cfg(feature = ...)`,
  `cfg!` or `cfg_attr` may be gated on it);
- a manifest's compatibility feature does more than forward the same feature;
- server-image.yml's CARGO_FEATURES or release-pair.py's PRODUCTION_FEATURES
  differs from the label the adapter expects;
- a Dockerfile no longer labels its image from CARGO_FEATURES;
- a crate the Dockerfiles build does not define every CARGO_FEATURES entry.
"""
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
COMPAT_FEATURES = ("supervisor_full_access",)
# The label the installed host release adapter (release.py prepare_fleet)
# requires. Change it only together with that host-owned adapter.
EXPECTED_LABEL = "project_environments,supervisor_full_access,provider_records,scoped_playbooks"
WORKFLOW = ".github/workflows/server-image.yml"
RELEASE_PAIR = "scripts/release-pair.py"
DOCKERFILES = ("Dockerfile", "Dockerfile.supervisor-host")
LABEL_LINE = 'io.agent-q.supervisor-features="${CARGO_FEATURES}"'
# Crates the Dockerfiles build with `--features $CARGO_FEATURES`.
BUILT_CRATES = ("crates/aq-server", "crates/aq-supervisor-host")
SKIP = {".git", "target", "__pycache__", ".pytest_cache", "node_modules"}


def files(root, pattern):
    for path in sorted(root.rglob(pattern)):
        if path.is_file() and not SKIP & set(path.relative_to(root).parts):
            yield path


def problems(root=ROOT):
    found = []
    names = "|".join(map(re.escape, COMPAT_FEATURES))
    mention = re.compile(rf"\b({names})\b")
    for path in files(root, "*.rs"):
        for number, line in enumerate(path.read_text(errors="replace").splitlines(), 1):
            if mention.search(line):
                found.append(f"{path.relative_to(root)}:{number}: Rust source references the "
                             f"compatibility-only feature: {line.strip()}")

    for path in files(root, "Cargo.toml"):
        features = tomllib.loads(path.read_text()).get("features", {})
        for name in COMPAT_FEATURES:
            if name in features and any(not entry.endswith("/" + name) or entry.startswith("dep:")
                                        for entry in features[name]):
                found.append(f"{path.relative_to(root)}: feature {name} must only forward "
                             f"`<crate>/{name}`, got {features[name]!r}")
            if name in features.get("default", []):
                found.append(f"{path.relative_to(root)}: {name} must not be a default feature")

    workflow = (root / WORKFLOW).read_text()
    values = re.findall(r"^  CARGO_FEATURES: (.*)$", workflow, re.MULTILINE)
    if values != [EXPECTED_LABEL]:
        found.append(f"{WORKFLOW}: CARGO_FEATURES must be exactly {EXPECTED_LABEL!r}, got {values!r}")

    pin = re.findall(r'^PRODUCTION_FEATURES = "(.*)"$', (root / RELEASE_PAIR).read_text(), re.MULTILINE)
    if pin != [EXPECTED_LABEL]:
        found.append(f"{RELEASE_PAIR}: PRODUCTION_FEATURES must be exactly {EXPECTED_LABEL!r}, got {pin!r}")

    for name in DOCKERFILES:
        if LABEL_LINE not in (root / name).read_text():
            found.append(f"{name}: the image must carry {LABEL_LINE}")

    for crate in BUILT_CRATES:
        defined = tomllib.loads((root / crate / "Cargo.toml").read_text()).get("features", {})
        missing = [f for f in EXPECTED_LABEL.split(",") if f not in defined]
        if missing:
            found.append(f"{crate}/Cargo.toml: features {missing} are not defined")
    return found


def main():
    found = problems()
    if found:
        sys.exit("\n".join(found))
    print(f"Compatibility features OK: {', '.join(COMPAT_FEATURES)} gate no code; "
          f"image label {EXPECTED_LABEL}")


if __name__ == "__main__":
    main()
