#!/usr/bin/env python3
"""Give build inputs content-addressed mtimes before a cached cargo build.

Usage: content-mtimes.py CACHE ROOT...

Dockerfile.supervisor-host shares one cargo target cache between every
branch and worktree built on a host. Cargo decides that a path crate is fresh
when no source file is newer than the crate's last compile, so mtimes copied
from another checkout can make it reuse a binary built from other sources.
Touching every source fixes that but rebuilds every path crate, every time.

This script keeps STATE (CACHE/.aq-content-mtimes.json, CACHE being the
cargo target directory) as path -> (content hash, mtime) for every file and
directory under ROOT. On each run a path keeps its stored mtime while its
content equals the stored hash, and gets the current time when its content
is new or changed. Invariant: a stored mtime m for content c means
every build in this cache since m saw exactly c, because any build that saw
other content reset m. A cargo unit compiled at or after m therefore read c,
and a unit compiled before m is stale by cargo's own check. Only crates whose
inputs changed are rebuilt, whatever mtimes the checkout had.

A directory's content is its sorted entry list. A changed directory (an entry
added or removed) also marks its direct files, or those of its nearest
ancestor that has files, so cargo's package-wide scans and
`rerun-if-changed=<dir>` notice a deleted file.

Soundness requires that every cargo build using the cache runs this script
first, against the same build path. Give the cache an id that only builds
running this script use, and change that id if the scheme changes. STATE is
written before cargo runs, so a failed build cannot leave units compiled from
content the state does not record. Missing, unreadable or foreign STATE makes
every path new: each then carries the current time, which is newer than every
cached unit, so cargo rebuilds every path crate.

That last step, and the invariant, hold only while the clock is ahead of the
cache. A clock that moved backwards (a stored mtime, or any file or directory
in CACHE, at or after the current time) leaves cached units that look newer
than any mtime this script could give a changed input, so cargo would reuse
units compiled from old content. The script then deletes everything inside
CACHE (never following a symlink out of it, and never anything else) before
it marks every path new: a cold build instead of a stale binary. If CACHE
cannot be cleared the script fails, so cargo does not run.
"""

import hashlib
import json
import os
import shutil
import stat
import sys
import time

FORMAT = "aq-content-mtimes/1"
STATE = ".aq-content-mtimes.json"


def digest_file(path):
    h = hashlib.sha256(b"f\0")
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def scan(roots):
    """Return {path: (kind, hash)} for every entry under roots (no symlink follow)."""
    entries = {}

    def visit(path):
        st = os.lstat(path)
        if stat.S_ISLNK(st.st_mode):
            target = os.readlink(path).encode("utf-8", "surrogateescape")
            entries[path] = ("l", hashlib.sha256(b"l\0" + target).hexdigest())
        elif stat.S_ISDIR(st.st_mode):
            names = sorted(os.listdir(path))
            h = hashlib.sha256(b"d\0")
            for name in names:
                child = os.path.join(path, name)
                kind = "d" if os.path.isdir(child) and not os.path.islink(child) else "e"
                h.update(kind.encode() + name.encode("utf-8", "surrogateescape") + b"\0")
            entries[path] = ("d", h.hexdigest())
            for name in names:
                visit(os.path.join(path, name))
        elif stat.S_ISREG(st.st_mode):
            entries[path] = ("f", digest_file(path))
        else:
            raise SystemExit(f"content-mtimes: unsupported file type: {path}")

    for root in roots:
        visit(os.path.normpath(root))
    return entries


def load_state(path):
    try:
        with open(path, encoding="utf-8") as f:
            state = json.load(f)
        if state.get("format") != FORMAT or state.get("cwd") != os.getcwd():
            return {}
        return {p: (h, int(m)) for p, (h, m) in state["entries"].items()}
    except (OSError, ValueError, KeyError, TypeError):
        return {}


def check_cache(cache, roots):
    """Refuse a CACHE that this script must not clear: a symlink, a file, or one overlapping the inputs."""
    if os.path.islink(cache) or (os.path.lexists(cache) and not os.path.isdir(cache)):
        raise SystemExit(f"content-mtimes: CACHE must be a directory, not a symlink or file: {cache}")
    real = os.path.realpath(cache)
    cwd = os.path.realpath(os.getcwd())
    if real == os.path.dirname(real) or real == cwd or cwd.startswith(real + os.sep):
        raise SystemExit(f"content-mtimes: CACHE must not contain the build directory: {cache}")
    for root in roots:
        r = os.path.realpath(root)
        if real == r or real.startswith(r + os.sep) or r.startswith(real + os.sep):
            raise SystemExit(f"content-mtimes: CACHE must not overlap the input {root}: {cache}")


def cache_ahead(cache, now):
    """Whether any file or directory inside cache has an mtime at or after now (symlinks not followed)."""
    try:
        with os.scandir(cache) as it:
            for entry in it:
                st = entry.stat(follow_symlinks=False)
                if st.st_mtime_ns >= now:
                    return True
                if stat.S_ISDIR(st.st_mode) and cache_ahead(entry.path, now):
                    return True
    except FileNotFoundError:
        pass
    return False


def clear_cache(cache):
    """Delete everything inside cache, keeping the directory itself (it may be a mount point)."""
    try:
        with os.scandir(cache) as it:
            entries = list(it)
        for entry in entries:
            if entry.is_dir(follow_symlinks=False):
                shutil.rmtree(entry.path)  # Unlinks symlinks inside; never follows them.
            else:
                os.unlink(entry.path)
    except OSError as error:
        raise SystemExit(
            f"content-mtimes: cannot clear {cache}, whose cached builds are ahead of the clock ({error}). "
            "Do not build from it: delete the cache (for Docker, `docker builder prune --filter "
            "type=exec.cachemount`), then build again."
        ) from error


def write_state(path, cwd, entries):
    tmp = path + ".tmp"
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump({"format": FORMAT, "cwd": cwd, "entries": entries}, f, sort_keys=True)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def main(argv):
    if len(argv) < 3:
        raise SystemExit("usage: content-mtimes.py CACHE ROOT...")
    cache, roots = argv[1], argv[2:]
    for root in roots:
        if os.path.isabs(root) or os.path.normpath(root).startswith(".."):
            raise SystemExit(f"content-mtimes: ROOT must be relative to the build directory: {root}")
    check_cache(cache, roots)
    state_path = os.path.join(cache, STATE)
    now = time.time_ns()
    previous = load_state(state_path)
    if any(m >= now for _, m in previous.values()) or cache_ahead(cache, now):
        print(f"content-mtimes: the cache is ahead of the clock; clearing {cache} and treating every input as new")
        clear_cache(cache)
        previous = {}
    entries = scan(roots)
    changed = {p for p, (_, h) in entries.items() if previous.get(p, (None,))[0] != h}
    # An added or removed entry changes its directory; mark that directory's
    # direct files (or the nearest ancestor's) so package scans see it.
    top = {os.path.normpath(r) for r in roots}
    for directory in [p for p in changed if entries[p][0] == "d"]:
        while True:
            files = [
                os.path.join(directory, n)
                for n in os.listdir(directory)
                if entries.get(os.path.join(directory, n), ("",))[0] == "f"
            ]
            changed.update(files)
            parent = os.path.dirname(directory)
            if files or directory in top or parent not in entries:
                break
            changed.add(parent)
            directory = parent
    state = {
        p: [h, now if p in changed else previous[p][1]] for p, (_, h) in entries.items()
    }
    write_state(state_path, os.getcwd(), state)
    # Files first: setting a file's mtime does not touch its directory's.
    for p in sorted(state, key=lambda p: entries[p][0] == "d"):
        mtime = state[p][1]
        os.utime(p, ns=(mtime, mtime), follow_symlinks=False)
    kept = len(entries) - len(changed)
    print(f"content-mtimes: {len(changed)} new or changed, {kept} unchanged of {len(entries)} paths")


if __name__ == "__main__":
    main(sys.argv)
