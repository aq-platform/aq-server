"""Scenario runner and reusable helpers for the two-worker recovery test (X7).

The runner enforces what a recovery scenario run must prove before anyone may
read it as a pass:

- the selection is explicit and nonempty, names only registered cases and, in
  CI mode (`require_all`), skips no required case;
- every fixture a selected case needs is present before any resource is made;
- every case makes at least one assertion through its context;
- every teardown action registered by a case or the backend runs, in reverse
  order, on success and on error, and its outcome is recorded;
- the evidence names the exact release inputs, each case's outcome, assertion
  count, sanitized event timeline and measurements, and the command that
  reproduces the run.

Synthetic repository builders (`plain_parent`, `lfs_fixture`,
`submodule_fixture`) and the grant mutations (`wrong_grant`, `revoked_grant`)
are deterministic and need only Git. They are shared by the image driver
(scripts/handoff-smoke.py) and its mocked driver tests
(scripts/test-handoff-smoke.py).
"""
from contextlib import contextmanager
import copy
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import time
import traceback
from typing import Callable

ROOT = Path(__file__).resolve().parents[1]

# Keys whose values never enter evidence, and value shapes that look like a
# bearer credential. The prefixes are assembled at run time so this file holds
# no credential-shaped literal.
SECRET_KEY = re.compile(r"(credential|token|secret|password|authorization|cookie|private|material)", re.I)
# The last alternative is the stack's disposable login (handoff_stack.import_login).
SECRET_VALUE = re.compile(r"\b(?:%s)[A-Za-z0-9_\-]{8,}|\bBearer\s+\S+|\beyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+"
                          r"|\baq-handoff-disposable-[0-9a-f]{8,}" % "|".join(
    prefix + "_" for prefix in ("aq" + "n", "aq" + "a", "aq" + "t", "sk" + "-ant")))
REDACTED = "[redacted]"


class ScenarioError(RuntimeError):
    """The run cannot be read as a pass."""


class SelectionError(ScenarioError):
    pass


class MissingFixture(ScenarioError):
    pass


def utc():
    return datetime.now(timezone.utc).isoformat()


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def sanitize(value):
    """A copy of `value` safe for retained evidence."""
    if isinstance(value, dict):
        return {key: REDACTED if SECRET_KEY.search(str(key)) else sanitize(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [sanitize(item) for item in value]
    if isinstance(value, str):
        return SECRET_VALUE.sub(REDACTED, value)
    return value


@dataclass(frozen=True)
class Case:
    """One registered scenario. `fixtures` names what preflight must find."""
    name: str
    run: Callable
    required: bool = True
    fixtures: tuple = ()
    description: str = ""


@dataclass
class Fixture:
    """A named prerequisite: `check()` returns None when present, else the reason it is missing."""
    name: str
    check: Callable


class Context:
    """What a case sees: assertions, timeline, measurements and teardown."""

    def __init__(self, case, backend, clock=time.monotonic):
        self.case = case
        self.backend = backend
        self.clock = clock
        self.assertions = 0
        self.timeline = []
        self.measurements = {}
        self.teardown = []
        self.started = clock()

    def check(self, condition, message):
        self.assertions += 1
        if not condition:
            raise AssertionError(f"{self.case.name}: {message}")

    def equal(self, actual, expected, message):
        self.assertions += 1
        if actual != expected:
            raise AssertionError(f"{self.case.name}: {message}: expected {expected!r}, got {actual!r}")

    def event(self, name, /, **fields):
        self.timeline.append(sanitize({"at": utc(), "elapsed_ms": int((self.clock() - self.started) * 1000),
                                       **fields, "event": name}))

    def measure(self, name, value):
        self.measurements[name] = sanitize(value)

    def defer(self, name, action):
        """Register a teardown action; actions run last-in first-out."""
        self.teardown.append((name, action))


def select(cases, requested, *, require_all):
    """The cases to run, in registry order. Refuses empty, unknown and (CI) partial selections."""
    names = [case.name for case in cases]
    if len(set(names)) != len(names):
        raise SelectionError("duplicate case names in the registry")
    unknown = sorted(set(requested) - set(names))
    if unknown:
        raise SelectionError("unknown cases: " + ", ".join(unknown))
    # No explicit selection runs every required case; an optional case runs only when named.
    wanted = set(requested) if requested else {case.name for case in cases if case.required}
    selected = [case for case in cases if case.name in wanted]
    if not selected:
        raise SelectionError("empty test selection")
    if require_all:
        skipped = [case.name for case in cases if case.required and case.name not in wanted]
        if skipped:
            raise SelectionError("required cases skipped: " + ", ".join(skipped))
    return selected


def preflight(selected, fixtures):
    """Every fixture of every selected case, checked before any resource is created."""
    missing = []
    checked = {}
    for case in selected:
        for name in case.fixtures:
            if name not in checked:
                fixture = fixtures.get(name)
                checked[name] = "no such fixture is registered" if fixture is None else fixture.check()
            if checked[name]:
                missing.append(f"{case.name}: {name} ({checked[name]})")
    if missing:
        raise MissingFixture("missing fixtures: " + "; ".join(missing))
    return sorted(checked)


def run_teardown(actions, record):
    """Run every action last-in first-out; one failure never skips the rest."""
    ok = True
    for name, action in reversed(actions):
        entry = {"name": name}
        try:
            action()
            entry["outcome"] = "done"
        except Exception as error:  # noqa: BLE001 - teardown records every failure
            ok = False
            entry.update(outcome="failed", error=sanitize(str(error) or type(error).__name__))
        record.append(entry)
    actions.clear()
    return ok


def release_identities(root=ROOT):
    """The exact pinned inputs a run exercised, from the checkout it ran from."""
    identities = {}
    for name in ("worker-candidate.json", "git-candidate.json"):
        path = root / "vendor" / name
        if path.exists():
            identities[name] = json.loads(path.read_text())
    return identities


class Runner:
    """Runs selected cases against one backend and writes evidence.json."""

    def __init__(self, cases, fixtures, backend, evidence_dir, *, require_all, argv, clock=time.monotonic):
        self.cases = cases
        self.fixtures = fixtures
        self.backend = backend
        self.evidence_dir = Path(evidence_dir)
        self.require_all = require_all
        self.clock = clock
        self.record = {"schema_version": 1, "kind": "two_worker_recovery", "started_at": utc(),
                       "reproduce": " ".join(shlex.quote(str(arg)) for arg in argv),
                       "require_all": require_all, "backend": getattr(backend, "kind", type(backend).__name__),
                       "release": release_identities(), "cases": [], "teardown": [], "outcome": "not_run"}

    def run(self, requested):
        status = 1
        backend_teardown = []
        setup_started = False
        try:
            selected = select(self.cases, requested, require_all=self.require_all)
            self.record["selected"] = [case.name for case in selected]
            self.record["fixtures"] = preflight(selected, self.fixtures)
            setup_started = True
            self.backend.setup(backend_teardown.append)
            failed = [case.name for case in selected if not self.run_case(case)]
            if failed:
                raise ScenarioError("failed cases: " + ", ".join(failed))
            self.record["outcome"] = "passed"
            status = 0
        except ScenarioError as error:
            self.record.update(outcome="failed", error=sanitize(str(error)))
        except Exception as error:  # noqa: BLE001 - recorded, then teardown still runs
            self.record.update(outcome="failed", error=sanitize(str(error) or type(error).__name__),
                               traceback=sanitize(traceback.format_exc()))
        finally:
            if not run_teardown(backend_teardown, self.record["teardown"]):
                status = 1
                if self.record["outcome"] == "passed":
                    self.record.update(outcome="failed", error="teardown failed")
            if setup_started:
                self.record["backend_identities"] = sanitize(self.backend.identities())
            self.record["finished_at"] = utc()
            self.record["assertions"] = sum(case.get("assertions", 0) for case in self.record["cases"])
            self.write()
        return status

    def run_case(self, case):
        context = Context(case, self.backend, self.clock)
        entry = {"id": case.name, "required": case.required, "started_at": utc()}
        self.record["cases"].append(entry)
        passed = False
        try:
            case.run(context)
            if context.assertions == 0:
                raise ScenarioError(f"{case.name}: made no assertions")
            passed = True
        except Exception as error:  # noqa: BLE001 - one case's failure is recorded and later cases still run
            entry.update(error=sanitize(str(error) or type(error).__name__))
            try:
                entry["diagnostics"] = sanitize(self.backend.diagnostics(case.name))
            except Exception as diagnostic:  # noqa: BLE001
                entry["diagnostics_error"] = sanitize(str(diagnostic))
        finally:
            entry["teardown"] = []
            if not run_teardown(context.teardown, entry["teardown"]):
                passed = False
                entry.setdefault("error", "teardown failed")
            entry.update(status="passed" if passed else "failed", assertions=context.assertions,
                         timeline=context.timeline, measurements=context.measurements,
                         duration_ms=int((self.clock() - context.started) * 1000), finished_at=utc())
        return passed

    def write(self):
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        (self.evidence_dir / "evidence.json").write_text(json.dumps(self.record, indent=2, sort_keys=True) + "\n")


# Synthetic repositories ---------------------------------------------------

GIT_ENV = {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0",
           "GIT_AUTHOR_NAME": "AQ Recovery Fixture", "GIT_AUTHOR_EMAIL": "fixture@invalid",
           "GIT_COMMITTER_NAME": "AQ Recovery Fixture", "GIT_COMMITTER_EMAIL": "fixture@invalid",
           "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z",
           "GIT_ALLOW_PROTOCOL": "file"}


def git(cwd, *args, input=None):
    env = {"PATH": os.environ.get("PATH", os.defpath), **GIT_ENV}
    result = subprocess.run(["git", "-c", "core.hooksPath=" + os.devnull, "-c", "protocol.file.allow=always", *args],
                            cwd=cwd, env=env, input=input, capture_output=True, timeout=60)
    if result.returncode:
        raise ScenarioError(f"git {args[0]} exited {result.returncode}: {result.stderr.decode(errors='replace')[-400:]}")
    return result.stdout.decode().strip()


def init(path, *, bare=False):
    path.mkdir(parents=True)
    git(path, "init", "--quiet", "--object-format=sha1", "--initial-branch=main", *(["--bare"] if bare else []))
    return path


def commit(checkout, message, files=None, remove=()):
    for name, data in (files or {}).items():
        target = checkout / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data if isinstance(data, bytes) else data.encode())
        git(checkout, "add", "--", name)
    for name in remove:
        git(checkout, "rm", "--quiet", "--", name)
    git(checkout, "commit", "--quiet", "--allow-empty", "-m", message)
    return git(checkout, "rev-parse", "HEAD")


@dataclass
class Repository:
    remote: Path
    checkout: Path
    commits: dict = field(default_factory=dict)
    facts: dict = field(default_factory=dict)


# The plain parent change a recovery run checkpoints on worker one and must
# find unchanged on worker two. scripts/handoff-fixture-agent.py makes exactly
# this edit (the driver tests keep the two equal).
PLAIN_BASE = {"README.md": "Two-worker recovery fixture.\n", "value.txt": "red\n"}
PLAIN_EDIT = {"value.txt": "green\n", "notes/checkpoint.txt": "edited before the managed checkpoint\n"}
# What the fixture agent does depends on the base it finds (see its docstring):
# `plain` and `held` make it edit, checkpoint and wait for a handoff; `settled`
# already holds the edit, so it concludes at once as a resumed attempt would.
BASES = {"plain": PLAIN_BASE, "held": PLAIN_BASE, "settled": {**PLAIN_BASE, **PLAIN_EDIT}}
# A refused grant read: the server's authorization and conflict answers.
REFUSED_STATUSES = (401, 403, 404, 409)


def plain_parent(root, kind="plain"):
    """A disposable authorized remote with one base commit and the expected edit."""
    remote = init(root / "parent.git", bare=True)
    checkout = init(root / "parent")
    base = commit(checkout, "Recovery fixture base", BASES[kind])
    git(checkout, "push", "--quiet", str(remote), "HEAD:refs/heads/main")
    return Repository(remote, checkout, {"base": base}, {"kind": kind, "edit": PLAIN_EDIT,
                                                         "edit_digest": tree_digest(PLAIN_EDIT)})


def tree_digest(files):
    return sha256(canonical({name: sha256(data.encode() if isinstance(data, str) else data)
                             for name, data in sorted(files.items())}))


LFS_PATH = "design/brand logo.bin"
LFS_ATTRIBUTES = "*.bin filter=lfs diff=lfs merge=lfs -text\n"


def lfs_bytes():
    return bytes(range(256)) * 4096


def lfs_pointer(data):
    return f"version https://git-lfs.github.com/spec/v1\noid sha256:{sha256(data)}\nsize {len(data)}\n".encode()


def lfs_fixture(root):
    """The X5 LFS repository, built without git-lfs: the pointer is the committed blob and
    the object is stored where Git LFS keeps it. Revision 2 appends b'revision 2'; a
    third commit reverts it. Every digest is computed independently of Git LFS."""
    remote = init(root / "lfs.git", bare=True)
    checkout = init(root / "lfs")
    commits, objects = {}, {}
    content = lfs_bytes()
    for label, data in (("revision-1", content), ("revision-2", content + b"revision 2")):
        oid = sha256(data)
        store = checkout / ".git/lfs/objects" / oid[:2] / oid[2:4] / oid
        store.parent.mkdir(parents=True, exist_ok=True)
        store.write_bytes(data)
        objects[label] = {"sha256": oid, "size": len(data)}
        commits[label] = commit(checkout, "LFS " + label, {"design/.gitattributes": LFS_ATTRIBUTES,
                                                           LFS_PATH: lfs_pointer(data)})
    git(checkout, "revert", "--no-edit", commits["revision-2"])
    commits["revert"] = git(checkout, "rev-parse", "HEAD")
    git(checkout, "push", "--quiet", str(remote), "HEAD:refs/heads/main")
    blob = git(checkout, "rev-parse", f"{commits['revision-1']}:{LFS_PATH}")
    return Repository(remote, checkout, commits, {"path": LFS_PATH, "mode": "100644", "blob_oid": blob,
                                                  "objects": objects})


SUBMODULE_PATH = "deps/shared"


def submodule_fixture(root):
    """Parent P records deps/shared as a 160000 gitlink to child commit A and declares it in
    .gitmodules. Child main then advances to B with different bytes, so A is the only valid
    original checkout."""
    child_remote = init(root / "child.git", bare=True)
    child = init(root / "child")
    first = commit(child, "Child A", {"shared.txt": "child revision A\n"})
    git(child, "push", "--quiet", str(child_remote), "HEAD:refs/heads/main")
    parent_remote = init(root / "submodule-parent.git", bare=True)
    parent = init(root / "submodule-parent")
    modules = f'[submodule "{SUBMODULE_PATH}"]\n\tpath = {SUBMODULE_PATH}\n\turl = {child_remote.as_uri()}\n'
    (parent / ".gitmodules").write_text(modules)
    git(parent, "add", ".gitmodules")
    git(parent, "update-index", "--add", "--cacheinfo", f"160000,{first},{SUBMODULE_PATH}")
    parent_commit = commit(parent, "Parent P pins child A")
    git(parent, "push", "--quiet", str(parent_remote), "HEAD:refs/heads/main")
    second = commit(child, "Child B", {"shared.txt": "child revision B\n"})
    git(child, "push", "--quiet", str(child_remote), "HEAD:refs/heads/main")
    modules_blob = git(parent, "rev-parse", f"{parent_commit}:.gitmodules")
    return Repository(parent_remote, parent, {"parent": parent_commit, "child-a": first, "child-b": second},
                      {"child_remote": child_remote, "path": SUBMODULE_PATH, "gitlink_oid": first,
                       "modules_blob_oid": modules_blob})


# Grants ------------------------------------------------------------------

def wrong_grant(grant):
    """The same grant bound to another attempt and revision; a worker must refuse it."""
    altered = copy.deepcopy(grant)
    binding = altered.setdefault("binding", {})
    binding["attempt_id"] = "00000000-0000-4000-8000-" + sha256(canonical(grant))[:12]
    if "checkout_head" in altered:
        altered["checkout_head"] = "0" * 40
    return altered


def wrong_attempt(attempt):
    """The same attempt record naming an attempt that does not exist; its grant must be refused."""
    altered = copy.deepcopy(attempt)
    altered["attempt_id"] = "00000000-0000-4000-8000-" + sha256(canonical(attempt))[:12]
    return altered


def revoked_grant(grant, revoked_at_ms):
    """The grant as seen after revocation: expired at `revoked_at_ms`."""
    altered = copy.deepcopy(grant)
    altered["expires_at_ms"] = min(int(altered.get("expires_at_ms", revoked_at_ms)), revoked_at_ms)
    altered["revoked"] = True
    return altered


@contextmanager
def measured(context, name, clock=time.monotonic):
    started = clock()
    try:
        yield
    finally:
        context.measure(name + "_ms", int((clock() - started) * 1000))


def directory_bytes(path):
    """Measured storage of one worker store (apparent bytes of regular files)."""
    total = 0
    for item in Path(path).rglob("*"):
        if item.is_file() and not item.is_symlink():
            total += item.stat().st_size
    return total
