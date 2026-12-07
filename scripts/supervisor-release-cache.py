#!/usr/bin/env python3
"""Choose the protected cargo target cache for a release supervisor image build.

Usage: supervisor-release-cache.py --tree TREE --tree-id TREE_ID --features F --out DOCKERFILE

The MS1 release adapter (host-control `release.py prepare`) builds
Dockerfile.supervisor-host from a pristine `git archive` of a protected main
commit. It used to rewrite the Dockerfile's target cache id to
`aq-supervisor-host-protected-tree-<git tree id>`, so every main revision,
even a test-only one, started from an empty cache (a cold release build of
aq-supervisor-host and the vendored playbooks binary).

This script is that rewrite step, kept in the repository. It reads
TREE/Dockerfile.supervisor-host and writes the Dockerfile to build to OUT
(outside TREE: the archive stays pristine), then prints one JSON object:

  mode "protected-content": the build stage runs scripts/content-mtimes.py in
    the same RUN as cargo, against a cache it alone may use, and covers every
    input it copies into /build. Cargo then rebuilds exactly the crates whose
    content changed, whatever the archive's mtimes, so one cache can serve
    compatible main revisions. The cache id is
    `aq-supervisor-host-protected-content-<key>`, where key hashes
      - this policy's scheme (POLICY),
      - the Dockerfile's own cache id (its content-mtimes scheme version),
      - the build stage's instructions, comments dropped (the digest-pinned
        toolchain image, environment, cargo commands and profile flags),
      - rust-toolchain.toml and scripts/content-mtimes.py,
      - the cargo features, sorted and deduplicated.
    Source changes reuse the cache (content-mtimes invalidates the changed
    crates); a toolchain, feature, build-recipe or scheme change gets a new,
    empty cache.
  mode "protected-tree": any other layout (a legacy Dockerfile with the touch
    step, no content-mtimes, an unpinned base image, an input outside the
    tracked roots, ...). The rewrite is exactly the adapter's original one:
    one cache per git tree.

Isolation: development builds (`docker build -f Dockerfile.supervisor-host`,
the smoke scripts) use the Dockerfile's literal id. A release id always starts
with `aq-supervisor-host-protected-`, and a Dockerfile whose literal id has
that prefix is treated as unsupported, so the intended development interface
never writes to a release cache. `sharing=locked` is kept, so concurrent
release builds on one cache still run one at a time.
"""

import argparse
import hashlib
import json
import os
import re
import shlex
import sys
from pathlib import Path

POLICY = "aq-supervisor-host-protected-content/1"
PROTECTED_PREFIX = "aq-supervisor-host-protected-"
CONTENT_PREFIX = PROTECTED_PREFIX + "content-"
TREE_PREFIX = PROTECTED_PREFIX + "tree-"
DOCKERFILE = "Dockerfile.supervisor-host"
SCRIPT_SOURCE = "scripts/content-mtimes.py"
WORKDIR = "/build"
# The adapter's original pattern, unchanged (the legacy rewrite uses it as is).
LEGACY_MOUNT = re.compile(r"id=([^,\s]+)(,sharing=locked,target=/build/target)")
MOUNT = re.compile(r"--mount=type=cache,id=([^,\s]+),sharing=locked,target=/build/target(?=\s)")


class Unsupported(Exception):
    pass


def instructions(text):
    """Logical Dockerfile instructions: comment lines dropped, continuations joined."""
    out, current = [], []
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        if line.rstrip().endswith("\\"):
            current.append(line.rstrip()[:-1].strip())
            continue
        current.append(line.strip())
        joined = " ".join(part for part in current if part)
        current = []
        if joined:
            out.append(joined)
    if current:
        raise Unsupported("the Dockerfile ends inside a line continuation")
    return out


def stage_of(lines, index):
    start = max(i for i in range(index + 1) if lines[i].split()[0].upper() == "FROM")
    end = next((i for i in range(index + 1, len(lines)) if lines[i].split()[0].upper() == "FROM"), len(lines))
    return lines[start:end]


def copy_targets(instruction):
    """(sources, destination) of a COPY without --from; None for anything else."""
    words = shlex.split(instruction)[1:]
    flags = [w for w in words if w.startswith("--")]
    words = [w for w in words if not w.startswith("--")]
    if any(f.startswith("--from") for f in flags) or len(words) < 2:
        return None
    return words[:-1], words[-1]


def roots_copied(stage, script_dest):
    """Top-level /build paths the stage copies from the context, and the content-mtimes copy."""
    roots, script = set(), False
    for instruction in stage:
        keyword = instruction.split()[0].upper()
        if keyword == "ADD":
            raise Unsupported("the build stage uses ADD")
        if keyword != "COPY":
            continue
        parsed = copy_targets(instruction)
        if parsed is None:
            raise Unsupported(f"unsupported COPY in the build stage: {instruction}")
        sources, dest = parsed
        if sources == [SCRIPT_SOURCE] and dest == script_dest:
            script = True
            continue
        if dest.startswith("/") and not (dest == WORKDIR or dest.startswith(WORKDIR + "/")):
            raise Unsupported(f"the build stage copies outside {WORKDIR}: {instruction}")
        rel = os.path.normpath(os.path.relpath(dest, WORKDIR) if dest.startswith("/") else dest)
        if rel.startswith(".."):
            raise Unsupported(f"the build stage copies outside {WORKDIR}: {instruction}")
        if rel == "." or dest.endswith("/") or len(sources) > 1:
            names = [os.path.basename(os.path.normpath(s)) for s in sources]
            paths = [os.path.normpath(os.path.join(rel, n)) for n in names]
        else:
            paths = [rel]
        roots.update(p.split("/")[0] for p in paths)
    if not script:
        raise Unsupported(f"the build stage does not copy {SCRIPT_SOURCE} to {script_dest}")
    return roots


def check_run(run):
    """The cache RUN: content-mtimes first, then cargo, all joined by &&. Returns (script, roots)."""
    words = shlex.split(run)[1:]
    words = [w for w in words if not w.startswith("--mount=")]
    if any(w in (";", "||", "|", "&") or w.endswith(";") for w in words):
        raise Unsupported("the cache RUN joins commands with something other than &&")
    commands, current = [], []
    for word in words:
        if word == "&&":
            commands.append(current)
            current = []
        else:
            current.append(word)
    commands.append(current)
    first = commands[0]
    if first[:2] != ["python3", "-I"] or len(first) < 5:
        raise Unsupported("the cache RUN does not start with `python3 -I <content-mtimes> STATE ROOT...`")
    script, state, roots = first[2], first[3], first[4:]
    if not os.path.normpath(state).startswith("target/"):
        raise Unsupported("the content-mtimes state is not inside the target cache")
    if any("cargo" in word for word in first):
        raise Unsupported("cargo runs before content-mtimes")
    if not any(command and command[0] == "cargo" for command in commands[1:]):
        raise Unsupported("the cache RUN does not run cargo")
    return script, {os.path.normpath(r).split("/")[0] for r in roots if not os.path.isabs(r)}


def normalize_features(features):
    return sorted({f for f in re.split(r"[\s,]+", features or "") if f})


def digest(data):
    return hashlib.sha256(data).hexdigest()


def content_plan(tree, text, features):
    lines = instructions(text)
    mounts = [(i, m) for i, line in enumerate(lines) for m in MOUNT.finditer(line)]
    if len(mounts) != 1 or len(LEGACY_MOUNT.findall(text)) != 1:
        raise Unsupported("expected exactly one locked /build/target cache mount")
    index, match = mounts[0]
    literal = match.group(1)
    if literal.startswith(PROTECTED_PREFIX):
        raise Unsupported(f"the Dockerfile's own cache id uses the release prefix {PROTECTED_PREFIX}")
    run = lines[index]
    if run.split()[0].upper() != "RUN":
        raise Unsupported("the cache mount is not on a RUN")
    stage = stage_of(lines, index)
    base = stage[0].split()
    if "@sha256:" not in (base[1] if len(base) > 1 else ""):
        raise Unsupported("the build stage's base image is not digest-pinned")
    if f"WORKDIR {WORKDIR}" not in stage:
        raise Unsupported(f"the build stage has no WORKDIR {WORKDIR}")
    script, roots = check_run(run)
    copied = roots_copied(stage, script)
    if not copied <= roots:
        raise Unsupported(f"content-mtimes does not cover {sorted(copied - roots)}")
    files = {}
    for name in ("rust-toolchain.toml", SCRIPT_SOURCE):
        path = tree / name
        if not path.is_file() or path.is_symlink():
            raise Unsupported(f"{name} is missing from the tree")
        files[name] = digest(path.read_bytes())
    inputs = {
        "policy": POLICY,
        "dockerfile_cache_id": literal,
        "build_stage": digest("\n".join(stage).encode()),
        "files": files,
        "features": normalize_features(features),
    }
    key = digest(json.dumps(inputs, sort_keys=True).encode())[:40]
    cache_id = CONTENT_PREFIX + key
    # Replace the id at its one occurrence in the raw text; nothing else changes.
    raw = LEGACY_MOUNT.search(text)
    if raw.group(1) != literal:
        raise Unsupported("the cache mount is not the one the build stage uses")
    return cache_id, text[: raw.start(1)] + cache_id + text[raw.end(1):], inputs


def legacy_plan(text, tree_id):
    cache_id = TREE_PREFIX + tree_id
    return cache_id, LEGACY_MOUNT.sub("id=" + cache_id + r"\2", text)


def plan(tree, tree_id, features):
    tree = Path(tree)
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", tree_id):
        raise SystemExit(f"supervisor-release-cache: not a git tree id: {tree_id!r}")
    text = (tree / DOCKERFILE).read_text()
    try:
        cache_id, rewritten, inputs = content_plan(tree, text, features)
        return {"mode": "protected-content", "cache_id": cache_id, "inputs": inputs}, rewritten
    except Unsupported as reason:
        cache_id, rewritten = legacy_plan(text, tree_id)
        return {"mode": "protected-tree", "cache_id": cache_id, "reason": str(reason)}, rewritten


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--tree", required=True, help="the pristine git archive of the protected commit")
    parser.add_argument("--tree-id", required=True, help="the commit's git tree id")
    parser.add_argument("--features", default="", help="the CARGO_FEATURES build argument")
    parser.add_argument("--out", required=True, help="where to write the Dockerfile to build (outside --tree)")
    args = parser.parse_args(argv)
    tree, out = Path(args.tree).resolve(), Path(args.out).resolve()
    if out == tree or tree in out.parents:
        raise SystemExit("supervisor-release-cache: --out must be outside --tree (keep the archive pristine)")
    result, dockerfile = plan(tree, args.tree_id, args.features)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(dockerfile)
    result["dockerfile"] = str(out)
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main(sys.argv[1:])
