"""Deterministic unpublished LFS history, shared by the agent and driver tests.

Only the supplied attempt channel records commits. No object is uploaded here;
the pinned worker must clean, stage, negotiate and push its own checkpoint.
"""
import hashlib
import json
from pathlib import Path
import time

PATH = "design/brand logo.bin"
ATTRIBUTES = "*.bin filter=lfs diff=lfs merge=lfs -text\n"
MARKER = "notes/lfs-custody-fixture.txt"
PUBLICATION_MARKER = "notes/lfs-publication-fixture.txt"
STEP = Path("/tmp/aq-lfs-step.json")
BUILD = "build/brand.txt"
SECONDARY_PATH = "design/reference.bin"
MESSAGES = ("LFS custody: first asset", "LFS custody: revision 2", "LFS custody: revert revision 2")


def versions():
    first = bytes(range(256)) * 4096
    return first, first + b"revision 2"


def secondary_bytes():
    return b"read-only reference\n" + bytes(reversed(range(256))) * 4096


def facts(data):
    return {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}


def pointer(data):
    return ("version https://git-lfs.github.com/spec/v1\n"
            f"oid sha256:{hashlib.sha256(data).hexdigest()}\nsize {len(data)}\n").encode()


def history(work, record):
    """First addition on a plain base, edit, revert in a new commit, no-op retry.

    `record(message)` is the real agent channel in the template. Tests supply a
    local channel backed by real Git and Git LFS; no pointer is written into the
    workspace by this fixture.
    """
    work = Path(work)
    asset = work / PATH
    if asset.exists():
        raise RuntimeError("first worker must start from a plain base without the asset")
    asset.parent.mkdir(parents=True, exist_ok=True)
    (asset.parent / ".gitattributes").write_text(ATTRIBUTES)
    first, second = versions()
    commits = []
    for message, data in zip(MESSAGES, (first, second, first), strict=True):
        asset.write_bytes(data)
        commits.append(record(message))
        if asset.read_bytes() != data:
            raise RuntimeError("checkpoint changed the materialized asset")
    if len(set(commits)) != 3:
        raise RuntimeError("asset addition, edit and revert must be distinct commits")
    if record("LFS custody: unchanged replay") != commits[-1]:
        raise RuntimeError("unchanged checkpoint replay changed the commit")
    return {"revisions": dict(zip(("revision-1", "revision-2", "revert"), commits, strict=True)),
            "objects": [facts(first), facts(second)], "materialized": facts(asset.read_bytes())}


def verify_blobs(read_blob, revisions):
    """Verify raw Git pointer bytes, including their final newline, independently of LFS."""
    first, second = versions()
    for name, data in (("revision-1", first), ("revision-2", second), ("revert", first)):
        if read_blob(revisions[name], PATH) != pointer(data):
            raise RuntimeError(f"{name}: raw Git pointer differs from independent bytes/length/SHA-256")
    return [facts(first), facts(second)]


def revision(number):
    """Independent asset bytes: revision 1 is the ticket's 1 MiB, later ones append their name."""
    first, _ = versions()
    return first if number == 1 else first + f"revision {number}".encode()


def build(work):
    """The task's build: it needs the asset's bytes, so a pointer can never build."""
    data = (Path(work) / PATH).read_bytes()
    if not data.startswith(versions()[0]):
        raise RuntimeError("the build found a pointer or other bytes in place of the asset")
    seen = facts(data)
    target = Path(work) / BUILD
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(f"{seen['sha256']} {seen['size']}\n")


def publication(work, record, observe, conclude, step=STEP):
    """Do the numbered steps the driver places in this sandbox, reporting each result.

    A step may build, write an asset revision or a text file, then records one
    commit. The last step concludes. Every report names the asset the sandbox
    holds, so a change made by another attempt is visible.
    """
    work, commits = Path(work), []

    def report(number, **fields):
        path = work / PATH
        observe("lfs-publication", step=number, commits=commits,
                asset=facts(path.read_bytes()) if path.exists() else None, **fields)
    report(0)
    number = 1
    while True:
        try:
            todo = json.loads(step.read_text())
        except FileNotFoundError:
            todo = {}
        if todo.get("step") != number:
            time.sleep(.2)
            continue
        if "conclude" in todo:
            report(number)
            return conclude(todo["conclude"])
        if todo.get("build"):
            build(work)
        if "revision" in todo:
            (work / PATH).write_bytes(revision(todo["revision"]))
        for name, text in todo.get("files", {}).items():
            (work / name).parent.mkdir(parents=True, exist_ok=True)
            (work / name).write_text(text)
        if todo.get("message"):
            commits.append(record(todo["message"]))
        report(number)
        number += 1
