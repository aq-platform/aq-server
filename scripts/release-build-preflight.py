#!/usr/bin/env python3
"""Check a source tree's release image build inputs without Docker or network.

  release-build-preflight.py [--root TREE]

The host release adapter and the image workflows build these targets from a
pristine checkout of the requested commit:

  Dockerfile                  server
  Dockerfile.worker           worker, synthetic-runtime
  Dockerfile.supervisor-host  its final stage

For every stage those targets reach, this preflight requires that:

  - each file or directory a `COPY` takes from the build context exists in the
    tree and is not excluded by .dockerignore (a missing vendor manifest fails
    `docker build` within seconds of starting);
  - the worker product targets copy only files the host release adapter
    passes to the worker build (WORKER_RELEASE_CONTEXT);
  - each inline `echo '<sha256>  <path>' | sha256sum -c` pin whose path is a
    context file, directly or through a single-file `COPY`, matches that
    file's bytes (a stale checksum);
  - the pinned worker candidate verifies: worker-candidate.sha256 and
    worker-candidate.json name the vendored archive, and
    worker-native-sources.sha256 matches the archive members and the copy
    embedded in Dockerfile.worker (check-worker-candidate.py --official).

Pins on files a stage downloads itself (Git LFS, the aq-git source fetch) are
outside the tree and are checked by the build. Exit 0 prints a JSON summary;
exit 1 lists every defect found.
"""
import argparse
import fnmatch
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import shlex
import sys

ROOT = Path(__file__).resolve().parents[1]
TARGETS = {
    "Dockerfile": ["server"],
    "Dockerfile.worker": ["worker", "synthetic-runtime"],
    "Dockerfile.supervisor-host": [None],
}
# The context files the host release adapter is known to pass to the worker
# image build: exactly what the worker product targets copied at bb01e1be, the
# last main the host deployed. Main 8174b22c (#1008, X6r) added a COPY of
# vendor/worker-native-sources.sha256, and every host deploy from then on failed
# at the build stage within seconds. Dockerfile.worker now embeds that inventory
# (check-worker-candidate.py renders the block). A new context file here needs
# the installed host adapter updated first; prefer embedding the input instead.
WORKER_RELEASE_CONTEXT = frozenset({
    "scripts/worker-init-volumes.sh",
    "vendor/aq-git-0.2.0/git-2.56.0.tar.xz",
    "vendor/aq-worker-source.tar.gz",
    "vendor/git-candidate.json",
    "vendor/worker-candidate.json",
    "vendor/worker-candidate.sha256",
})
PIN = re.compile(r"echo '([0-9a-f]{64})  ([^' ]+)' \| sha256sum (?:-c|--check) -")


def instructions(text):
    """Logical Dockerfile instructions: comment lines dropped, continuations joined."""
    out, current = [], []
    for line in text.splitlines():
        if line.lstrip().startswith("#") or (not current and not line.strip()):
            continue
        if line.rstrip().endswith("\\"):
            current.append(line.rstrip()[:-1].strip())
            continue
        current.append(line.strip())
        out.append(" ".join(part for part in current if part))
        current = []
    if current:
        out.append(" ".join(part for part in current if part))
    return out


def stages(text):
    """[(name or None, base, [instructions])] in file order."""
    found = []
    for instruction in instructions(text):
        keyword = instruction.split(None, 1)[0].upper()
        if keyword == "FROM":
            words = [w for w in instruction.split()[1:] if not w.startswith("--")]
            name = words[2] if len(words) >= 3 and words[1].upper() == "AS" else None
            found.append((name, words[0], []))
        elif found:
            found[-1][2].append(instruction)
    return found


def reached(all_stages, target):
    """Indexes of the stages building `target` (None: the last stage) needs."""
    names = {name: index for index, (name, _, _) in enumerate(all_stages) if name}
    if target is None:
        start = len(all_stages) - 1
    elif target in names:
        start = names[target]
    else:
        raise ValueError(f"no build target {target!r}")
    seen, pending = set(), [start]
    while pending:
        index = pending.pop()
        if index in seen:
            continue
        seen.add(index)
        _, base, body = all_stages[index]
        if base in names:
            pending.append(names[base])
        for instruction in body:
            for source in re.findall(r"--from=([^\s,]+)", instruction):
                if source in names:
                    pending.append(names[source])
    return sorted(seen)


def copy_sources(instruction):
    """Context sources and destination of a COPY without --from, else None."""
    words = shlex.split(instruction)
    if words[0].upper() != "COPY" or any(w.startswith("--from=") for w in words):
        return None
    args = [w for w in words[1:] if not w.startswith("--")]
    return args[:-1], args[-1]


def ignore_patterns(root):
    path = root / ".dockerignore"
    if not path.is_file():
        return []
    return [line.strip().rstrip("/") for line in path.read_text().splitlines()
            if line.strip() and not line.startswith("#")]


def ignored(relative, patterns):
    parts = Path(relative).parts
    prefixes = ["/".join(parts[:n]) for n in range(1, len(parts) + 1)]
    return any(fnmatch.fnmatch(prefix, pattern) for prefix in prefixes for pattern in patterns
               if not pattern.startswith("!"))


def check_dockerfile(root, dockerfile, targets):
    defects, copied, pins = [], set(), 0
    path = root / dockerfile
    if not path.is_file():
        return [f"{dockerfile}: missing"], copied, pins
    all_stages = stages(path.read_text())
    patterns = ignore_patterns(root)
    needed = set()
    for target in targets:
        try:
            needed.update(reached(all_stages, target))
        except ValueError as error:
            defects.append(f"{dockerfile}: {error}")
    for index in sorted(needed):
        destinations, directories = {}, []
        for instruction in all_stages[index][2]:
            copy = copy_sources(instruction)
            if copy:
                sources, destination = copy
                for source in sources:
                    copied.add(source)
                    if not (root / source).exists():
                        defects.append(f"{dockerfile}: COPY source {source} is missing from the tree")
                    elif ignored(source, patterns):
                        defects.append(f"{dockerfile}: COPY source {source} is excluded by .dockerignore")
                target = destination.removeprefix("./").rstrip("/")
                for source in sources:
                    if len(sources) == 1 and not destination.endswith("/"):
                        destinations[destination] = source
                        destinations[target] = source
                    if (root / source).is_dir() and target == source.rstrip("/"):
                        directories.append(source.rstrip("/") + "/")
                continue
            for digest, pinned in PIN.findall(instruction):
                source = destinations.get(pinned)
                if source is None and any(pinned.startswith(prefix) for prefix in directories):
                    source = pinned
                if source is None or not (root / source).is_file():
                    continue
                pins += 1
                actual = hashlib.sha256((root / source).read_bytes()).hexdigest()
                if actual != digest:
                    defects.append(f"{dockerfile}: stale checksum for {source}: pinned {digest}, tree has {actual}")
    if dockerfile == "Dockerfile.worker":
        defects += [f"{dockerfile}: COPY source {source} is outside the host release build context "
                    "(embed it in the Dockerfile, or update the host adapter before adding it)"
                    for source in sorted(copied - WORKER_RELEASE_CONTEXT)]
    return defects, copied, pins


def check_worker(root):
    spec = importlib.util.spec_from_file_location("check_worker_candidate", ROOT / "scripts/check-worker-candidate.py")
    module = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(ROOT / "scripts"))
    try:
        spec.loader.exec_module(module)
    finally:
        sys.path.remove(str(ROOT / "scripts"))
    module.ROOT = root
    vendor = root / "vendor"
    manifest = json.loads((vendor / "worker-candidate.json").read_text())
    expected = f"{manifest['archive_sha256']}  {manifest['archive']}\n"
    if (vendor / "worker-candidate.sha256").read_text() != expected:
        raise ValueError("vendor/worker-candidate.sha256 does not name the candidate archive digest")
    return module.candidate(official=True)["source_revision"]


def preflight(root):
    defects, summary = [], {"root": str(root), "dockerfiles": {}}
    for dockerfile, targets in TARGETS.items():
        found, copied, pins = check_dockerfile(root, dockerfile, targets)
        defects += found
        summary["dockerfiles"][dockerfile] = {"targets": [t or "(final stage)" for t in targets],
                                              "context_sources": sorted(copied), "checked_pins": pins}
    if any("vendor/aq-worker-source.tar.gz" in d["context_sources"] for d in summary["dockerfiles"].values()):
        try:
            summary["worker_source_revision"] = check_worker(root)
        except (ValueError, KeyError, OSError) as error:
            defects.append(f"worker candidate: {error}")
    return defects, summary


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    defects, summary = preflight(args.root.resolve())
    if defects:
        print("release build preflight failed:", file=sys.stderr)
        for defect in defects:
            print(f"  - {defect}", file=sys.stderr)
        return 1
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
