#!/usr/bin/env python3
"""Give build inputs content-addressed mtimes before a cached cargo build.

Usage: content-mtimes.py STATE ROOT...

Dockerfile.supervisor-host shares one cargo target cache between every
branch and worktree built on a host. Cargo decides that a path crate is fresh
when no source file is newer than the crate's last compile, so mtimes copied
from another checkout can make it reuse a binary built from other sources.
Touching every source fixes that but rebuilds every path crate, every time.

This script keeps STATE (at the top of the cache) as path -> (content hash,
mtime) for every file and directory under ROOT. On each run a path keeps its
stored mtime while its content equals the stored hash, and gets a new stamp
when its content is new or changed: the current time, but never earlier than
one nanosecond after the newest mtime of anything already in the cache.
Invariant: a stored mtime m for content c means every build in this cache
since m saw exactly c, because any build that saw other content reset m. A
cargo unit compiled at or after m therefore read c, and a unit compiled before
m is stale by cargo's own check. Only crates whose inputs changed are rebuilt,
whatever mtimes the checkout had.

Every mtime cargo compares a source against (its invocation timestamps,
dep-info files and build script outputs) is a file in the cache. A new stamp
is therefore newer than all of them even when the wall clock has stepped back
since they were written, so cargo cannot reuse a unit built from other
content. (A WSL2 host was seen stepping its clock back by 4.3 s every 30 s.)
A clock step during a build can still make cargo rebuild a unit it did not
need to; that is cargo's own mtime check and is safe. A file in the cache
dated in the future makes every run a full rebuild until the clock passes it.

A directory's content is its sorted entry list. A changed directory (an entry
added or removed) also marks its direct files, or those of its nearest
ancestor that has files, so cargo's package-wide scans and
`rerun-if-changed=<dir>` notice a deleted file.

Soundness requires that every cargo build using the cache runs this script
first, against the same build path. Give the cache an id that only builds
running this script use, and change that id if the scheme changes. STATE is
written before cargo runs, so a failed build cannot leave units compiled from
content the state does not record. Missing, unreadable or foreign STATE, and
a clock that moved backwards behind a stored mtime, make every path new (a
full rebuild).
"""

import hashlib
import json
import os
import stat
import sys
import time

FORMAT = "aq-content-mtimes/1"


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


def newest_mtime(directory):
    """The newest mtime (ns) of any entry under directory, 0 if it has none."""
    newest, pending = 0, [directory]
    while pending:
        try:
            listing = os.scandir(pending.pop())
        except (FileNotFoundError, NotADirectoryError):
            continue
        with listing:
            for entry in listing:
                newest = max(newest, entry.stat(follow_symlinks=False).st_mtime_ns)
                if entry.is_dir(follow_symlinks=False):
                    pending.append(entry.path)
    return newest


def load_state(path):
    try:
        with open(path, encoding="utf-8") as f:
            state = json.load(f)
        if state.get("format") != FORMAT or state.get("cwd") != os.getcwd():
            return {}
        return {p: (h, int(m)) for p, (h, m) in state["entries"].items()}
    except (OSError, ValueError, KeyError, TypeError):
        return {}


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
        raise SystemExit("usage: content-mtimes.py STATE ROOT...")
    state_path, roots = argv[1], argv[2:]
    for root in roots:
        if os.path.isabs(root) or os.path.normpath(root).startswith(".."):
            raise SystemExit(f"content-mtimes: ROOT must be relative to the build directory: {root}")
    now = time.time_ns()
    previous = load_state(state_path)
    if any(m >= now for _, m in previous.values()):
        print("content-mtimes: stored mtime is in the future; treating every input as new")
        previous = {}
    # After everything cargo recorded in this cache, whatever the clock says.
    stamp = max(now, newest_mtime(os.path.dirname(os.path.abspath(state_path))) + 1)
    if stamp > now:
        print(f"content-mtimes: the clock is {(stamp - now) / 1e9:.3f} s behind this cache; "
              "stamping changed inputs after its newest file")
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
        p: [h, stamp if p in changed else previous[p][1]] for p, (_, h) in entries.items()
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
