"""Deterministic direct-child fixture shared by the sandbox agent, the packaged
driver (scripts/child-pin-smoke.py) and its local tests.

Children are distinct registered projects. Child 0 is the mixed child: its
`design/brand logo.bin` is Git LFS tracked. Its history is A (revision 1 asset),
C (revision 1 plus b'revision 2') and B (another proof, asset reverted), so main
B is neither retained pin. Children 1-5 have A and B with different proof bytes.
The parent pins A (or C for the mixed child) as mode 160000 gitlinks declared in
a committed .gitmodules. The parent carries MANIFEST, which tells the agent the
exact bytes it must find under each read-only mount; it grants nothing.

Only the Python standard library is used: the template runs this file as is.
"""
import errno
import hashlib
import json
import os
from pathlib import Path, PurePosixPath

LFS_PATH = "design/brand logo.bin"
LFS_ATTRIBUTES = "*.bin filter=lfs diff=lfs merge=lfs -text\n"
MANIFEST = "notes/child-pin-fixture.json"
PARENT_EDIT = "notes/parent-edit.txt"
PARENT_EDIT_TEXT = "parent-only edit next to read-only children\n"
OUTPUT = "out/child-pin-build.json"
RESUMED = "out/child-pin-resumed.json"
PARENT_FILES = {"README.md": "Child pin fixture parent.\n", "value.txt": "red\n"}
# The agent's modes: `handoff` waits for the owner stop after each checkpoint
# (first and successor alike), `conclude` reports its result at once.
MODES = ("handoff", "conclude")


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def asset(revision):
    first = bytes(range(256)) * 4096
    return first if revision == 1 else first + b"revision 2"


def pointer(data):
    return f"version https://git-lfs.github.com/spec/v1\noid sha256:{sha256(data)}\nsize {len(data)}\n"


def facts(data):
    return {"sha256": sha256(data), "size": len(data)}


def child_path(index):
    return "deps/shared" if index == 0 else f"deps/child{index}"


def child_name(index):
    return "shared" if index == 0 else f"child{index}"


def child_url(index):
    # A declaration only: AQ never uses it as authority or for network access.
    return f"../private-child{index}"


def revisions(index):
    """Ordered (label, files) commits of child `index`; the last is main B."""
    def proof(label):
        return {"proof.txt": f"private child {index} revision {label}\n"}
    if index:
        return [("A", proof("A")), ("B", proof("B"))]
    lfs = {"design/.gitattributes": LFS_ATTRIBUTES}
    return [("A", {**proof("A"), **lfs, LFS_PATH: pointer(asset(1))}),
            ("C", {**proof("C"), **lfs, LFS_PATH: pointer(asset(2))}),
            ("B", {**proof("B"), **lfs, LFS_PATH: pointer(asset(1))})]


def lfs_objects(index):
    """{label: bytes} of the tracked asset each retained mixed revision needs."""
    return {"A": asset(1), "C": asset(2)} if index == 0 else {}


def expected_tree(index, label):
    """What the sandbox must see under the child mount at `label`: the checked-out
    files, with the LFS asset materialized (never its pointer)."""
    files = dict(revisions(index))[label]
    tree = {}
    for name, text in files.items():
        data = text.encode()
        if name == LFS_PATH:
            data = asset(2 if label == "C" else 1)
        tree[name] = facts(data)
    return tree


def modules(count):
    return "".join(f'[submodule "{child_name(i)}"]\n\tpath = {child_path(i)}\n\turl = {child_url(i)}\n'
                   for i in range(count))


def manifest(count, labels, mode):
    """`labels` maps child index to the pinned label (A, or C for the mixed child)."""
    if mode not in MODES:
        raise ValueError(f"unknown mode {mode!r}")
    return {"schema_version": 1, "mode": mode, "children": [
        {"index": i, "path": child_path(i), "label": labels.get(i, "A"),
         "files": expected_tree(i, labels.get(i, "A"))} for i in range(count)]}


def parent_files(count, labels, mode):
    return {**PARENT_FILES, ".gitmodules": modules(count),
            MANIFEST: json.dumps(manifest(count, labels, mode), indent=1, sort_keys=True) + "\n"}


def blob_oid(data):
    """Git's SHA-1 blob object ID of `data`."""
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def declaration_identity(index):
    """The server's canonical declaration digest (aq-server submodules::Declaration::identity):
    compact JSON with sorted keys. The driver still takes the digest the owner check reports."""
    body = {"keys": {"url": child_url(index)}, "name": child_name(index), "path": child_path(index)}
    return sha256(json.dumps(body, sort_keys=True, separators=(",", ":")).encode())


# Agent side -----------------------------------------------------------------

def literal(path):
    pure = PurePosixPath(path)
    if not path or pure.is_absolute() or str(pure) != path or any(p in (".", "..", ".git") for p in pure.parts):
        raise ValueError(f"not a literal relative path: {path!r}")
    return path


def read_tree(root):
    """Every regular file below `root` with its digest and size; links are refused."""
    root = Path(root)
    found = {}
    for item in sorted(root.rglob("*")):
        relative = item.relative_to(root).as_posix()
        if item.is_symlink():
            raise ValueError(f"unexpected link in a child mount: {relative}")
        if item.is_file():
            found[relative] = facts(item.read_bytes())
    return found


def write_refusals(mount, name):
    """Try to append to a child file and to create one beside it. Both must fail."""
    results = {}
    for label, target, flags in (("append", mount / name, os.O_WRONLY | os.O_APPEND),
                                 ("create", mount / ".aq-write-probe", os.O_WRONLY | os.O_CREAT | os.O_EXCL)):
        try:
            fd = os.open(target, flags, 0o644)
        except OSError as error:
            results[label] = errno.errorcode.get(error.errno, str(error.errno))
            continue
        os.close(fd)
        results[label] = "written"
    return results


REFUSED = {"EROFS", "EACCES", "EPERM"}


def build(work, document):
    """Hash every child file under its mount, prove each mount refuses writes, and
    write the build output and the parent edit in the parent only."""
    work = Path(work)
    report = {"children": []}
    for child in document["children"]:
        mount = work / literal(child["path"])
        seen = read_tree(mount)
        if seen != child["files"]:
            raise ValueError(f"{child['path']}: mounted files differ from the pinned {child['label']}")
        refusals = write_refusals(mount, sorted(child["files"])[0])
        if not set(refusals.values()) <= REFUSED:
            raise ValueError(f"{child['path']}: a child mount accepted a write")
        if read_tree(mount) != child["files"]:
            raise ValueError(f"{child['path']}: a refused write changed the child")
        report["children"].append({"path": child["path"], "label": child["label"], "files": seen,
                                   "refusals": refusals})
    report["digest"] = sha256(json.dumps(report["children"], sort_keys=True).encode())
    (work / OUTPUT).parent.mkdir(parents=True, exist_ok=True)
    (work / OUTPUT).write_text(json.dumps(report, indent=1, sort_keys=True) + "\n")
    (work / PARENT_EDIT).parent.mkdir(parents=True, exist_ok=True)
    (work / PARENT_EDIT).write_text(PARENT_EDIT_TEXT)
    return report


def resume(work, document):
    """A successor on another worker: the parent edit survived, the children are exact again."""
    work = Path(work)
    if (work / PARENT_EDIT).read_text() != PARENT_EDIT_TEXT:
        raise ValueError("the successor lost the parent edit")
    before = json.loads((work / OUTPUT).read_text())
    report = build(work, document)
    if report["digest"] != before["digest"]:
        raise ValueError("the successor saw other child bytes than its predecessor")
    (work / RESUMED).write_text(json.dumps({"digest": report["digest"]}, sort_keys=True) + "\n")
    return report


# Driver side ----------------------------------------------------------------

def check_result_tree(entries, count, labels, pins, modules_blob):
    """Check `git ls-tree -r --full-tree` rows of a pushed parent result: each child
    path is still exactly its mode 160000 gitlink, nothing is committed below it,
    .gitmodules is the reviewed blob, and the build output and parent edit exist.
    `pins` maps child index to {label: oid}. Returns the problems found."""
    problems = []
    rows = {}
    for line in entries:
        meta, _, path = line.partition("\t")
        mode, kind, oid = meta.split()
        rows[path] = (mode, kind, oid)
    for index in range(count):
        path = child_path(index)
        want = pins[index][labels.get(index, "A")]
        if rows.get(path) != ("160000", "commit", want):
            problems.append(f"{path}: gitlink is {rows.get(path)}, not {want}")
        below = [name for name in rows if name.startswith(path + "/")]
        if below:
            problems.append(f"{path}: child files were committed in the parent: {below[:3]}")
    if rows.get(".gitmodules", (None, None, None))[2] != modules_blob:
        problems.append(".gitmodules changed")
    for name in (OUTPUT, PARENT_EDIT):
        if rows.get(name, (None,))[0] != "100644":
            problems.append(f"{name} is missing from the parent result")
    return problems
