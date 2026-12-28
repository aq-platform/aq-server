#!/usr/bin/env python3
"""Git workspaces X9: staged enablement, monitoring and rollback of Git LFS and direct child mounts.

Runbook: docs/operations/git-rollout.md. Three commands:

  gate     Reads the X8 qualification report of one exact candidate
           (`<report-dir>/sha256-<hex>.json`, schema aq-git-qualification-1)
           and decides each rollout stage: enable, pending or blocked. Only a
           `trusted` report naming the exact digest (and commit, when given)
           counts, and only `pass` passes. A fixture report is listed as
           synthetic and never enables anything. A report that names another
           candidate is refused (exit 2), so a replay cannot pass as this one.
  drill    The upgrade, staged rollout and rollback drill. With --backend
           images, it runs against aq-server and two enrolled workers and
           records mode: real. The default fixture backend uses real Git
           repositories (file:// only) hold the sources: central custody is a
           bare repository per source with retention refs and a
           content-addressed LFS store; worker caches and checkouts are their
           own directories. The control plane is a fixture: one JSON document
           (what a database dump holds) with the rules the server applies
           (capability waits, holds, rechecks, backup references, the release
           sweep). Its results carry `mode: fixture`. Feature stages the
           fixture enables are recorded as
           `drill_override` next to the real gate decision.
  summary  One table of storage, cache reuse, transfer bytes, peak memory,
           recovery latency, waits and failed handoffs from existing
           telemetry: drill and two-worker evidence (evidence.json), X8
           reports and the server's /api/platform/diagnostics document. Each
           row says whether it is real or synthetic.

Exit codes: 0 success (pending allowed), 1 a check or required stage failed,
2 refused input (bad candidate, replayed or malformed report, unsafe path).
"""
import argparse
import json
import os
from pathlib import Path
import re
import resource
import shutil
import stat
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import handoff_scenarios as hs  # noqa: E402

SCHEMA = "aq-git-rollout-1"
QUAL_SCHEMA = "aq-git-qualification-1"
QUAL_STAGES = ("pinned_logo", "six_pins", "private_publication", "submodule_checkpoint", "docker_desktop_copyback")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
COMMIT = re.compile(r"[0-9a-f]{40}")
POINTER = re.compile(rb"version https://git-lfs\.github\.com/spec/v1\noid sha256:([0-9a-f]{64})\nsize ([0-9]+)\n")
LFS, CHILD = "lfs_v1", "submodule_v1"
# Rollout stages in enablement order: (stage, worker capabilities, qualification stages it needs).
STAGES = (
    ("ordinary", (), ()),
    ("lfs", (LFS,), ("pinned_logo", "private_publication")),
    ("single_child", (CHILD,), ("submodule_checkpoint",)),
    ("six_children", (CHILD,), ("submodule_checkpoint", "six_pins")),
    ("mixed", (LFS, CHILD), ("pinned_logo", "private_publication", "submodule_checkpoint", "six_pins")),
    # Feature work on Docker Desktop workers only. Linux workers never wait on it.
    ("docker_desktop", (LFS, CHILD), ("docker_desktop_copyback",)),
)
STAGE_CAPS = {name: set(caps) for name, caps, _ in STAGES}
# The bounded scheduled recheck of a held task (same shape as X8's revisit).
RECHECK_FIRST_MS, RECHECK_MAX_MS, RECHECK_MAX_CHECKS = 3_600_000, 86_400_000, 12
FIXTURE_MARK = ".aq-rollout-fixture"


class Refused(Exception):
    """Input the driver will not act on (exit 2)."""


class DrillError(AssertionError):
    pass


# Gate ---------------------------------------------------------------------

def gate(candidate, report_dir, commit=None):
    """The rollout decision for each stage from the exact candidate's qualification report."""
    if not DIGEST.fullmatch(candidate or ""):
        raise Refused(f"candidate must be an immutable sha256 digest, got {candidate!r}")
    if commit is not None and not COMMIT.fullmatch(commit):
        raise Refused(f"commit must be 40 hex characters, got {commit!r}")
    path = Path(report_dir) / f"sha256-{candidate[7:]}.json"
    real, synthetic, source = {}, {}, None
    if path.is_file():
        raw = path.read_bytes()
        try:
            report = json.loads(raw)
        except ValueError as error:
            raise Refused(f"{path.name} is not JSON: {error}") from None
        if not isinstance(report, dict) or report.get("schema") != QUAL_SCHEMA:
            raise Refused(f"{path.name} is not an {QUAL_SCHEMA} report")
        named = report.get("candidate") if isinstance(report.get("candidate"), dict) else {}
        if named.get("digest") != candidate:
            raise Refused(f"{path.name} names candidate {named.get('digest')!r}; a replayed report never counts "
                          f"for {candidate}")
        if commit is not None and named.get("commit") != commit:
            raise Refused(f"{path.name} names commit {named.get('commit')!r}, not {commit}")
        mode = report.get("mode")
        stages = report.get("stages")
        if mode not in ("trusted", "fixture") or not isinstance(stages, dict):
            raise Refused(f"{path.name} has mode {mode!r} or no stages")
        bucket = real if mode == "trusted" else synthetic
        for name, stage in stages.items():
            if name not in QUAL_STAGES or not isinstance(stage, dict) \
                    or stage.get("status") not in ("pass", "fail", "pending"):
                raise Refused(f"{path.name} has a malformed stage {name!r}")
            bucket[name] = {k: stage.get(k) for k in ("status", "outcome", "prerequisite", "checked_at",
                                                      "next_check_at")}
        source = {"path": str(path), "sha256": hs.sha256(raw), "mode": mode, "commit": named.get("commit"),
                  "updated_at": report.get("updated_at")}

    def status(stage):
        return real.get(stage, {}).get("status", "pending")

    decisions = []
    for name, caps, needs in STAGES:
        failed = [q for q in needs if status(q) == "fail"]
        waiting = [q for q in needs if status(q) == "pending"]
        decisions.append({"stage": name, "decision": "blocked" if failed else "pending" if waiting else "enable",
                          "capabilities": list(caps), "requires": list(needs), "failed": failed, "pending": waiting})
    pending = [{"stage": q, "outcome": real.get(q, {}).get("outcome") or "never_checked",
                "prerequisite": real.get(q, {}).get("prerequisite"),
                "next_check_at": real.get(q, {}).get("next_check_at")}
               for q in QUAL_STAGES if status(q) == "pending"]
    return {"schema": SCHEMA, "candidate": {"digest": candidate, "commit": commit}, "report": source,
            "real": real, "synthetic": synthetic, "pending_external": pending, "stages": decisions}


def decision(gate_doc, stage):
    return next(s["decision"] for s in gate_doc["stages"] if s["stage"] == stage)


# Fixture sources (real Git, file:// only) -----------------------------------

def directory_bytes(path):
    """Apparent regular-file bytes; Git maintenance can remove files during a scan."""
    total = 0
    for item in Path(path).rglob("*"):
        try:
            entry = item.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(entry.st_mode):
            total += entry.st_size
    return total


def git_bytes(cwd, *args):
    """Raw stdout of one Git command (hs.git decodes and strips)."""
    result = subprocess.run(["git", *args], cwd=cwd, env={"PATH": os.environ.get("PATH", os.defpath), **hs.GIT_ENV},
                            capture_output=True, timeout=60, check=True)
    return result.stdout


def git_ok(cwd, *args):
    """Stripped stdout, or None when Git exits non-zero."""
    try:
        return hs.git(cwd, *args)
    except hs.ScenarioError:
        return None


def lfs_put(store, data):
    oid = hs.sha256(data)
    path = Path(store) / oid[:2] / oid[2:4] / oid
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return oid


def lfs_get(store, oid, size):
    """Bytes of one object, verified by SHA-256 and size; None when absent or wrong."""
    path = Path(store) / oid[:2] / oid[2:4] / oid
    if not path.is_file():
        return None
    data = path.read_bytes()
    return data if len(data) == int(size) and hs.sha256(data) == oid else None


def pointers(repo, commit):
    """{path: (oid, size)} of every LFS pointer in one commit's tree."""
    found = {}
    for line in hs.git(repo, "ls-tree", "-r", "-l", commit).splitlines():
        meta, name = line.split("\t", 1)
        _, kind, oid, size = meta.split()
        if kind == "blob" and int(size) < 200:
            match = POINTER.fullmatch(git_bytes(repo, "cat-file", "blob", oid))
            if match:
                found[name] = (match.group(1).decode(), int(match.group(2)))
    return found


def tree_files(repo, commit):
    """{path: sha256} of every blob, and {path: oid} of every gitlink."""
    files, links = {}, {}
    for line in hs.git(repo, "ls-tree", "-r", commit).splitlines():
        meta, name = line.split("\t", 1)
        mode, kind, oid = meta.split()
        if kind == "commit":
            links[name] = oid
        else:
            files[name] = hs.sha256(git_bytes(repo, "cat-file", "blob", oid))
    return files, links


def upstream(root, name, files, *, lfs=None, links=None):
    """A bare upstream with one commit of `files`, LFS assets (stored in `<name>.lfs`) and gitlinks."""
    remote = hs.init(root / "upstream" / f"{name}.git", bare=True)
    work = hs.init(root / "upstream" / f"{name}.work")
    for path, data in (lfs or {}).items():
        lfs_put(root / "upstream" / f"{name}.lfs", data)
        files = {**files, path: hs.lfs_pointer(data), ".gitattributes": "*.bin filter=lfs diff=lfs merge=lfs -text\n"}
    for path, (url, oid) in (links or {}).items():
        modules = (work / ".gitmodules").read_text() if (work / ".gitmodules").exists() else ""
        (work / ".gitmodules").write_text(modules + f'[submodule "{path}"]\n\tpath = {path}\n\turl = {url}\n')
        hs.git(work, "add", ".gitmodules")
        hs.git(work, "update-index", "--add", "--cacheinfo", f"160000,{oid},{path}")
    head = hs.commit(work, f"{name} base", files)
    hs.git(work, "push", "--quiet", str(remote), "HEAD:refs/heads/main")
    return remote, head


# Fixture control plane ------------------------------------------------------

class Plane:
    """See the module docstring. `state` is the database; `central` holds the sources."""

    def __init__(self, root, state=None):
        self.root = Path(root)
        self.central = self.root / "central"
        self.lfs = self.central / "lfs"
        self.lfs.mkdir(parents=True, exist_ok=True)
        (self.root / FIXTURE_MARK).touch()
        self.state = state or {
            "version": "release-1", "project_revision": 1, "now_ms": 0, "stages": {}, "overrides": {},
            "sources": {}, "workers": {}, "tasks": {}, "operations": {}, "handles": {}, "backups": {},
            "escalations": [], "notifications": [], "seq": 0,
            "metrics": {"transfer_bytes": 0, "cache_hits": 0, "cache_misses": 0, "failed_handoffs": 0,
                        "handoffs": 0, "recovery_ms": [], "wait_ms": [], "publish_calls": 0}}

    # Persistence: a restart reloads the state document, like a server restart.
    def restart(self):
        return Plane(self.root, json.loads(json.dumps(self.state)))

    def advance(self, ms):
        self.state["now_ms"] += ms

    @property
    def now(self):
        return self.state["now_ms"]

    def next_id(self, prefix):
        self.state["seq"] += 1
        return f"{prefix}-{self.state['seq']}"

    def notify(self, kind, **fields):
        """An existing change notification: every hold is rechecked at the next tick."""
        self.state["notifications"].append({"kind": kind, "at_ms": self.now, **fields})
        for item in list(self.state["tasks"].values()) + list(self.state["operations"].values()):
            if item.get("hold"):
                item["hold"]["notified"] = True

    # Configuration ---------------------------------------------------
    def add_source(self, name, remote, *, caps=(), children=(), granted=True):
        central = hs.init(self.central / f"{name}.git", bare=True)
        hs.git(central, "fetch", "--quiet", str(remote), "+refs/heads/*:refs/heads/*")
        store = Path(str(remote)[:-4] + ".lfs")
        if store.is_dir():
            for item in store.rglob("*"):
                if item.is_file():
                    lfs_put(self.lfs, item.read_bytes())
        self.state["sources"][name] = {"upstream": str(remote), "central": str(central), "caps": sorted(caps),
                                       "children": list(children), "granted": granted, "last_change_at_ms": self.now}

    def sync(self, name):
        """Central fetch of upstream branches only; retention refs are never pruned."""
        source = self.state["sources"][name]
        hs.git(source["central"], "fetch", "--quiet", "--force", source["upstream"], "+refs/heads/*:refs/heads/*")

    def set_grant(self, name, granted):
        self.state["sources"][name].update(granted=granted, last_change_at_ms=self.now)
        self.notify("grant_changed", source=name, granted=granted)

    def bump_revision(self):
        self.state["project_revision"] += 1
        self.notify("project_revision", revision=self.state["project_revision"])

    def add_worker(self, name, caps=(), runtime="linux"):
        cache = self.root / "workers" / name
        cache.mkdir(parents=True, exist_ok=True)
        self.state["workers"][name] = {"caps": sorted(caps), "runtime": runtime, "release": self.state["version"],
                                       "online": True, "busy": None, "cache": str(cache)}
        self.notify("worker_registered", worker=name)

    def set_release(self, worker, release, caps):
        """A worker re-registers on another release, advertising that release's capabilities."""
        self.state["workers"][worker].update(release=release, caps=sorted(caps))
        self.notify("worker_capabilities", worker=worker)

    def readers(self, caps):
        return [n for n, w in self.state["workers"].items() if w["online"] and set(caps) <= set(w["caps"])]

    def enable(self, stage, gate_doc, *, drill=False):
        """Open new grants for one stage. Capable readers must be registered first, and the
        exact candidate's gate must say `enable`; the drill alone may override, recorded as such."""
        if STAGE_CAPS[stage] and not self.readers(STAGE_CAPS[stage]):
            raise Refused(f"{stage}: no online worker advertises {sorted(STAGE_CAPS[stage])}; "
                          "enable capable readers before issuing new grants")
        real = decision(gate_doc, stage)
        if real != "enable":
            if not drill:
                raise Refused(f"{stage}: the candidate's qualification says {real}")
            self.state["overrides"][stage] = {"real_decision": real, "enabled_by": "drill_override"}
        self.state["stages"][stage] = True
        self.notify("stage_enabled", stage=stage)

    def rollback(self, *stages):
        """Stop new feature assignments. Readers, handles, caches and delivery stay."""
        for stage in stages:
            self.state["stages"][stage] = False
        self.notify("stage_rolled_back", stages=list(stages))

    # Scheduling ------------------------------------------------------
    def needs(self, name):
        source = self.state["sources"][name]
        caps = set(source["caps"])
        for child in source["children"]:
            caps |= {CHILD, *self.state["sources"][child]["caps"]}
        return caps

    def stage_of(self, name):
        caps, children = self.needs(name), self.state["sources"][name]["children"]
        if {LFS, CHILD} <= caps:
            return "mixed"
        if LFS in caps:
            return "lfs"
        if CHILD in caps:
            return "six_children" if len(children) > 1 else "single_child"
        return "ordinary"

    def add_task(self, name, source):
        self.state["tasks"][name] = {"source": source, "state": "queued", "attempts": 0, "budget": 3,
                                     "worker": None, "hold": None, "handles": [], "checkout": None}
        return name

    def blocker(self, task):
        source = task["source"]
        stage = self.stage_of(source)
        if stage != "ordinary" and not self.state["stages"].get(stage):
            return (source, "feature_not_enabled", "release configuration",
                    f"enable the {stage} stage once the candidate's qualification passes")
        for name in [source, *self.state["sources"][source]["children"]]:
            if not self.state["sources"][name]["granted"]:
                return (name, "missing_grant", "GitHub App installation",
                        f"grant the AQ GitHub App read access to {name}")
        return None

    def capable(self, task):
        caps = self.needs(task["source"])
        for name, worker in self.state["workers"].items():
            desktop = worker["runtime"] == "docker_desktop" and caps
            if worker["online"] and worker["busy"] is None and caps <= set(worker["caps"]) \
                    and not (desktop and not self.state["stages"].get("docker_desktop")):
                return name
        return None

    def fingerprint(self, source):
        """What an escalation is about: unchanged state is never escalated twice."""
        return hs.sha256(hs.canonical([self.state["sources"][source]["granted"], sorted(
            (n, w["caps"], w["online"]) for n, w in self.state["workers"].items()), self.state["stages"]]))

    def hold(self, item, source, cause, service, action):
        previous = item.get("hold")
        same = previous and (previous["source"], previous["cause"]) == (source, cause)
        checks = previous["checks"] + 1 if same else 1
        delay = min(RECHECK_FIRST_MS * 2 ** (checks - 1), RECHECK_MAX_MS)
        item["hold"] = {"source": source, "cause": cause, "responsible_service": service, "next_action": action,
                        "last_change_at_ms": previous["last_change_at_ms"] if same else self.now,
                        "since_ms": previous["since_ms"] if same else self.now, "checks": checks,
                        "next_check_at_ms": self.now + delay if checks < RECHECK_MAX_CHECKS else None,
                        "notified": False}
        key = hs.sha256(hs.canonical([source, cause, self.fingerprint(source)]))
        if all(e["key"] != key for e in self.state["escalations"]):
            self.state["escalations"].append({"key": key, "source": source, "cause": cause,
                                              "responsible_service": service, "next_action": action,
                                              "at_ms": self.now})

    def due(self, item):
        hold = item.get("hold")
        return hold is None or hold["notified"] or (hold["next_check_at_ms"] is not None
                                                    and self.now >= hold["next_check_at_ms"])

    def release_hold(self, item):
        if item.get("hold"):
            self.state["metrics"]["wait_ms"].append(self.now - item["hold"]["since_ms"])
            item["hold"] = None

    def tick(self):
        for name, task in self.state["tasks"].items():
            if task["state"] not in ("queued", "held") or not self.due(task):
                continue
            blocked = self.blocker(task)
            worker = None if blocked else self.capable(task)
            if blocked or worker is None:
                caps = sorted(self.needs(task["source"]))
                self.hold(task, *(blocked or (task["source"], "no_capable_worker", "worker readiness",
                                              f"register a worker whose qualified runtime advertises {caps}")))
                task["state"] = "held"
                continue
            self.release_hold(task)
            self.start(name, worker)
        for operation in self.state["operations"].values():
            if operation["state"] == "waiting" and self.due(operation):
                self.publish(operation)

    def start(self, name, worker):
        task = self.state["tasks"][name]
        task.update(state="running", worker=worker, attempts=task["attempts"] + 1)
        self.state["workers"][worker]["busy"] = name
        base = task["handles"][-1] if task["handles"] else None
        task["checkout"] = str(self.materialize(worker, task["source"], name, base))
        # The range a checkpoint uploads starts where the first attempt started.
        task.setdefault("base", hs.git(task["checkout"], "rev-parse", "HEAD"))

    # Sources on workers ------------------------------------------------
    def cache(self, worker, source):
        """The worker's object cache of one source: a miss clones from central custody, a hit fetches."""
        path = Path(self.state["workers"][worker]["cache"]) / f"{source}.git"
        central = self.state["sources"][source]["central"]
        if path.is_dir():
            self.state["metrics"]["cache_hits"] += 1
            hs.git(path, "fetch", "--quiet", "--force", central, "+refs/*:refs/*")
        else:
            self.state["metrics"]["cache_misses"] += 1
            hs.git(self.root, "clone", "--quiet", "--bare", "--no-local", central, str(path))
            hs.git(path, "fetch", "--quiet", "--force", central, "+refs/*:refs/*")
            self.state["metrics"]["transfer_bytes"] += directory_bytes(path / "objects")
        return path

    def materialize(self, worker, source, label, handle=None):
        """A checkout of the source's main, or of a retained handle, with every LFS object hydrated."""
        cache = self.cache(worker, source)
        checkout = Path(self.state["workers"][worker]["cache"]) / "checkouts" / label
        shutil.rmtree(checkout, ignore_errors=True)
        hs.git(self.root, "clone", "--quiet", "--no-checkout", str(cache), str(checkout))
        head = self.state["handles"][handle]["head"] if handle else hs.git(cache, "rev-parse", "refs/heads/main")
        hs.git(checkout, "checkout", "--quiet", "--detach", head)
        for path, (oid, size) in pointers(checkout, head).items():
            data = lfs_get(self.lfs, oid, size)
            if data is None:
                raise DrillError(f"{source}: central LFS object {oid} for {path} is missing or corrupt")
            lfs_put(checkout / ".git/lfs/objects", data)
            self.state["metrics"]["transfer_bytes"] += len(data)
        return checkout

    def edit(self, task, files, message, lfs=None):
        checkout = Path(self.state["tasks"][task]["checkout"])
        for path, data in (lfs or {}).items():
            lfs_put(checkout / ".git/lfs/objects", data)
            files = {**files, path: hs.lfs_pointer(data)}
        return hs.commit(checkout, message, files)

    def revert(self, task, commit):
        checkout = Path(self.state["tasks"][task]["checkout"])
        hs.git(checkout, "revert", "--no-edit", commit)
        return hs.git(checkout, "rev-parse", "HEAD")

    def retain(self, source, head, consumer, base=None):
        """A retention handle in central custody: refs/aq/retain/<handle> on the exact head."""
        handle = self.next_id("handle")
        hs.git(self.state["sources"][source]["central"], "update-ref", f"refs/aq/retain/{handle}", head)
        self.state["handles"][handle] = {"source": source, "head": head, "base": base, "consumer": consumer,
                                         "released": False}
        return handle

    def checkpoint(self, task):
        """Upload the unpublished range (commits and LFS objects) to central custody and retain it."""
        record = self.state["tasks"][task]
        checkout = Path(record["checkout"])
        source = self.state["sources"][record["source"]]
        head = hs.git(checkout, "rev-parse", "HEAD")
        base = record["base"]
        hs.git(checkout, "push", "--quiet", source["central"], f"{head}:refs/aq/upload/{task}")
        for commit in hs.git(checkout, "rev-list", f"{base}..{head}").split():
            for oid, size in pointers(checkout, commit).values():
                data = lfs_get(checkout / ".git/lfs/objects", oid, size)
                if data is None:
                    raise DrillError(f"{task}: the worker lacks LFS object {oid} of {commit}")
                lfs_put(self.lfs, data)
        handle = self.retain(record["source"], head, task, base)
        hs.git(source["central"], "update-ref", "-d", f"refs/aq/upload/{task}")
        record["handles"].append(handle)
        return handle

    def finish(self, task):
        """The attempt ends; publication is a separate delivery operation, retried on its own."""
        record = self.state["tasks"][task]
        self.state["workers"][record["worker"]]["busy"] = None
        record["state"] = "delivering"
        operation = self.next_id("publish")
        self.state["operations"][operation] = {"task": task, "handle": record["handles"][-1], "state": "waiting",
                                               "attempts_at_start": record["attempts"], "calls": 0, "hold": None}
        self.publish(self.state["operations"][operation])
        return operation

    def publish(self, operation):
        record = self.state["tasks"][operation["task"]]
        handle = self.state["handles"][operation["handle"]]
        source = self.state["sources"][handle["source"]]
        operation["calls"] += 1
        self.state["metrics"]["publish_calls"] += 1
        if not source["granted"]:
            return self.hold(operation, handle["source"], "missing_grant", "GitHub App installation",
                             f"grant the AQ GitHub App write access to {handle['source']}")
        if not Path(source["upstream"]).is_dir():
            return self.hold(operation, handle["source"], "upstream_unavailable", "upstream Git host",
                             "restore the upstream and AQ retries the publication")
        hs.git(source["central"], "push", "--quiet", "--force", source["upstream"], f"{handle['head']}:refs/heads/main")
        self.sync(handle["source"])
        self.release_hold(operation)
        operation["state"] = "published"
        record["state"] = "done"
        handle["released"] = True

    def handoff(self, task, worker):
        """The attempt's worker stops; a successor on `worker` resumes from the retained checkpoint."""
        record = self.state["tasks"][task]
        self.state["metrics"]["handoffs"] += 1
        started = time.monotonic()
        previous = record["worker"]
        if previous:
            self.state["workers"][previous]["busy"] = None
        if not record["handles"] or worker not in self.readers(self.needs(record["source"])):
            self.state["metrics"]["failed_handoffs"] += 1
            raise DrillError(f"{task}: no retained checkpoint or {worker} cannot read {record['source']}")
        self.start(task, worker)
        self.state["metrics"]["recovery_ms"].append(int((time.monotonic() - started) * 1000))
        return record["checkout"]

    # Backup, upgrade, sweep and restore ---------------------------------
    def backup(self, backup, expires_at_ms, *, sources=True):
        """The database dump plus, unless `sources` is False, one backup reference (its own
        retention handle) per live source handle, kept until `expires_at_ms`."""
        references = []
        if sources:
            for handle, record in list(self.state["handles"].items()):
                if not record["released"]:
                    pin = self.retain(record["source"], record["head"], f"backup:{backup}", record["base"])
                    references.append({"handle": handle, "pin": pin})
        self.state["backups"][backup] = {"expires_at_ms": expires_at_ms, "references": references,
                                         "verified": False}
        dump = self.root / "backups" / f"{backup}.json"
        dump.parent.mkdir(exist_ok=True)
        dump.write_text(json.dumps(self.state, sort_keys=True))
        return dump

    def verify_backup(self, backup):
        """Restore the dump into a scratch plane and check database and source coverage together:
        every unreleased handle in the dump must have a live backup reference whose commits and
        LFS objects central custody still serves. Returns the problems (empty when restorable)."""
        dump = json.loads((self.root / "backups" / f"{backup}.json").read_text())
        restored = dump["backups"].get(backup)
        problems = [] if restored else [f"{backup}: the dump does not contain its own backup record"]
        covered = {r["handle"]: r["pin"] for r in (restored or {}).get("references", [])}
        for handle, record in dump["handles"].items():
            if record["released"] or record["consumer"].startswith("backup:"):
                continue
            pin = covered.get(handle)
            if pin is None:
                problems.append(f"{record['source']}: unpublished {record['head']} of {record['consumer']} has "
                                "no backup reference; a database dump alone cannot recover it")
                continue
            problems += self.check_range(record["source"], f"refs/aq/retain/{pin}", record["base"], record["head"])
        if not problems:
            self.state["backups"][backup]["verified"] = True
        return problems

    def check_range(self, source, ref, base, head):
        central = self.state["sources"][source]["central"]
        if git_ok(central, "rev-parse", "--verify", "--quiet", ref) != head:
            return [f"{source}: {ref} does not hold {head}"]
        problems = []
        span = f"{base}..{head}" if base else head
        for commit in hs.git(central, "rev-list", span).split():
            for path, (oid, size) in pointers(central, commit).items():
                if lfs_get(self.lfs, oid, size) is None:
                    problems.append(f"{source}: LFS object {oid} ({path} at {commit}) is missing or corrupt")
        return problems

    def upgrade(self, release, backup):
        if not self.state["backups"].get(backup, {}).get("verified"):
            raise Refused(f"upgrade to {release} needs a verified backup; {backup} is not verified")
        self.state["version"] = release
        self.notify("server_upgraded", release=release)

    def release(self, consumer):
        for record in self.state["handles"].values():
            if record["consumer"] == consumer:
                record["released"] = True

    def expire(self, backup):
        for reference in self.state["backups"].pop(backup)["references"]:
            self.state["handles"][reference["pin"]]["released"] = True

    def cache_pressure(self):
        """Drop every worker cache and checkout that no running attempt uses."""
        busy = {w["busy"] for w in self.state["workers"].values()}
        for worker in self.state["workers"].values():
            for path in Path(worker["cache"]).glob("*.git"):
                shutil.rmtree(path)
            for path in Path(worker["cache"]).glob("checkouts/*"):
                if path.name not in busy:
                    shutil.rmtree(path)

    def sweep(self):
        """The release sweep: drop released handles' refs, prune unreachable commits, then delete
        every LFS object no remaining ref reaches. Fixtures only."""
        if not (self.root / FIXTURE_MARK).is_file():
            raise Refused(f"{self.root} is not a disposable drill fixture")
        for backup in [b for b, r in self.state["backups"].items() if r["expires_at_ms"] <= self.now]:
            self.expire(backup)
        kept = set()
        for name, source in self.state["sources"].items():
            central = Path(source["central"]).resolve()
            if self.root.resolve() not in central.parents:
                raise Refused(f"{central} is outside the drill fixture")
            for handle, record in self.state["handles"].items():
                if record["source"] == name and record["released"]:
                    hs.git(central, "update-ref", "-d", f"refs/aq/retain/{handle}")
            hs.git(central, "reflog", "expire", "--expire=now", "--all")
            hs.git(central, "gc", "--quiet", "--prune=now")
            for commit in hs.git(central, "rev-list", "--all").split():
                kept |= {oid for oid, _ in pointers(central, commit).values()}
        removed = []
        for path in self.lfs.rglob("*"):
            if path.is_file() and path.name not in kept:
                path.unlink()
                removed.append(path.name)
        return sorted(removed)

    def cold_restore(self, worker, backup):
        """A worker with an empty cache restores every reference of `backup` from central custody
        alone and reports what it verified: tips, every LFS object of each range and child pins."""
        started = time.monotonic()
        verified = {}
        for reference in self.state["backups"][backup]["references"]:
            record = self.state["handles"][reference["pin"]]
            problems = self.check_range(record["source"], f"refs/aq/retain/{reference['pin']}", record["base"],
                                        record["head"])
            if problems:
                raise DrillError("; ".join(problems))
            checkout = self.materialize(worker, record["source"], f"restore-{reference['pin']}", reference["pin"])
            span = f"{record['base']}..{record['head']}" if record["base"] else record["head"]
            assets = {oid for commit in hs.git(checkout, "rev-list", span).split()
                      for oid, _ in pointers(checkout, commit).values()}
            files, links = tree_files(checkout, record["head"])
            verified[reference["handle"]] = {"source": record["source"], "head": record["head"],
                                             "assets": sorted(assets), "files": files, "links": links,
                                             "checkout": str(checkout)}
        self.state["metrics"]["recovery_ms"].append(int((time.monotonic() - started) * 1000))
        return verified

    def offline(self, *, upstreams=(), workers=()):
        for name in upstreams:
            shutil.rmtree(self.state["sources"][name]["upstream"])
        for name in workers:
            self.state["workers"][name].update(online=False, busy=None)
            shutil.rmtree(self.state["workers"][name]["cache"])

    def measurements(self):
        metrics = self.state["metrics"]
        return {"storage_bytes": {"central": directory_bytes(self.central),
                                  "workers": directory_bytes(self.root / "workers")},
                "cache_reuse": {"hits": metrics["cache_hits"], "misses": metrics["cache_misses"]},
                "transfer_bytes": metrics["transfer_bytes"],
                "peak_rss_kib": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
                "recovery_ms": metrics["recovery_ms"], "wait_ms": metrics["wait_ms"],
                "handoffs": metrics["handoffs"], "failed_handoffs": metrics["failed_handoffs"]}


# Drill cases --------------------------------------------------------------

ASSET_V1 = bytes(range(256)) * 64
ASSET_V2 = ASSET_V1 + b"unpublished intermediate revision"
SHARED_ASSET = b"asset bytes shared by two consumers\n" * 64
OVERRIDE_GATE = None  # set by `drill`: the candidate's gate document (pending everywhere without one)


def pending_gate():
    return gate("sha256:" + "0" * 64, Path(tempfile.gettempdir()) / "aq-rollout-no-reports")


def world(ctx, *, children=0, mixed=False):
    """A plane with an ordinary project, an LFS project and, on request, a parent with
    `children` direct children (`mixed`: the first child carries an LFS asset)."""
    root = ctx.backend.case_root(ctx.case.name)
    plane = Plane(root)
    remote, _ = upstream(root, "ordinary", {"README.md": "ordinary\n"})
    plane.add_source("ordinary", remote)
    remote, _ = upstream(root, "assets", {"README.md": "assets\n"}, lfs={"design/logo.bin": ASSET_V1})
    plane.add_source("assets", remote, caps=(LFS,))
    links, names = {}, []
    for index in range(children):
        name = f"child{index + 1}"
        assets = {"child/asset.bin": SHARED_ASSET} if mixed and index == 0 else None
        remote, head = upstream(root, name, {f"{name}.txt": f"{name} revision A\n"}, lfs=assets)
        plane.add_source(name, remote, caps=(LFS,) if assets else ())
        links[f"deps/{name}"] = (remote.as_uri(), head)
        names.append(name)
    if children:
        remote, _ = upstream(root, "parent", {"README.md": "parent\n"}, links=links,
                             lfs={"design/logo.bin": ASSET_V1} if mixed else None)
        plane.add_source("parent", remote, caps=(LFS,) if mixed else (), children=names)
    return plane


def gate_doc():
    return OVERRIDE_GATE or pending_gate()


def run_until(ctx, plane, task, state, ticks=4):
    for _ in range(ticks):
        plane.tick()
        if plane.state["tasks"][task]["state"] == state:
            return
    ctx.equal(plane.state["tasks"][task]["state"], state, f"{task} state")


def upgrade_backup_restore(ctx):
    plane = world(ctx)
    plane.add_worker("worker-one", (LFS,))
    plane.add_worker("worker-two", (LFS,))
    plane.enable("lfs", gate_doc(), drill=True)
    work = plane.add_task("lfs-edit", "assets")
    ordinary = plane.add_task("ordinary-1", "ordinary")
    run_until(ctx, plane, work, "running")
    run_until(ctx, plane, ordinary, "running")
    plane.edit(work, {"notes.txt": "in flight\n"}, "unpublished asset edit", lfs={"design/logo.bin": ASSET_V2})
    handle = plane.checkpoint(work)
    head = plane.state["handles"][handle]["head"]
    # A database dump alone cannot recover the unpublished commit or its asset.
    plane.backup("dump-only", plane.now + 3_600_000, sources=False)
    problems = plane.verify_backup("dump-only")
    ctx.check(any(head in p and "no backup reference" in p for p in problems), f"dump-only backup refused: {problems}")
    with_refusal(ctx, lambda: plane.upgrade("release-2", "dump-only"), "needs a verified backup")
    plane.backup("pre-upgrade", plane.now + 86_400_000)
    ctx.equal(plane.verify_backup("pre-upgrade"), [], "database and sources restore together")
    plane.upgrade("release-2", "pre-upgrade")
    ctx.event("upgraded", release="release-2", backup="pre-upgrade", head=head)
    # Ordinary work continues across the upgrade.
    plane.edit(ordinary, {"ordinary.txt": "done\n"}, "ordinary change")
    plane.checkpoint(ordinary)
    plane.finish(ordinary)
    ctx.equal(plane.state["tasks"][ordinary]["state"], "done", "ordinary work published after the upgrade")
    after = plane.add_task("ordinary-2", "ordinary")
    run_until(ctx, plane, after, "running")
    plane.edit(after, {"later.txt": "after the upgrade\n"}, "ordinary change after the upgrade")
    plane.checkpoint(after)
    plane.finish(after)
    ctx.equal(plane.state["tasks"][after]["state"], "done", "new ordinary work after the upgrade")
    # The in-flight checkpoint resumes on the other worker, with the same bytes.
    plane.offline(workers=["worker-one"])
    checkout = Path(plane.handoff(work, "worker-two"))
    ctx.equal(hs.git(checkout, "rev-parse", "HEAD"), head, "the successor resumes at the retained head")
    ctx.equal(lfs_get(checkout / ".git/lfs/objects", hs.sha256(ASSET_V2), len(ASSET_V2)), ASSET_V2,
              "the unpublished asset is hydrated on the other worker")
    ctx.measure("drill", plane.measurements())


def staged_rollout(ctx):
    plane = world(ctx, children=6)
    plane.add_worker("legacy", ())
    for stage in ("lfs", "single_child"):
        with_refusal(ctx, lambda s=stage: plane.enable(s, gate_doc(), drill=True), "enable capable readers")
    plane.add_worker("capable", (LFS, CHILD))
    plane.add_worker("desktop", (LFS, CHILD), runtime="docker_desktop")
    # A single-child parent and a mixed parent (child asset) beside the six-child parent.
    root = ctx.backend.case_root(ctx.case.name)
    remote, head = upstream(root, "solo-child", {"solo.txt": "solo A\n"})
    plane.add_source("solo-child", remote)
    remote, _ = upstream(root, "solo-parent", {"README.md": "solo\n"}, links={"deps/solo": (remote.as_uri(), head)})
    plane.add_source("solo-parent", remote, children=["solo-child"])
    remote, head = upstream(root, "asset-child", {"a.txt": "A\n"}, lfs={"child.bin": SHARED_ASSET})
    plane.add_source("asset-child", remote, caps=(LFS,))
    remote, _ = upstream(root, "mixed-parent", {"README.md": "mixed\n"}, lfs={"design/logo.bin": ASSET_V1},
                         links={"deps/asset": (remote.as_uri(), head)})
    plane.add_source("mixed-parent", remote, caps=(LFS,), children=["asset-child"])
    order = (("ordinary", "ordinary"), ("lfs", "assets"), ("single_child", "solo-parent"),
             ("six_children", "parent"), ("mixed", "mixed-parent"))
    ctx.equal([plane.stage_of(source) for _, source in order], [stage for stage, _ in order], "stage of each source")
    ctx.equal(len(plane.state["sources"]["parent"]["children"]), 6, "six distinct children")
    done = 0
    for stage, source in order:
        if stage != "ordinary":
            plane.enable(stage, gate_doc(), drill=True)
        task = plane.add_task(f"{stage}-task", source)
        background = plane.add_task(f"{stage}-ordinary", "ordinary")
        run_until(ctx, plane, task, "running")
        run_until(ctx, plane, background, "running")
        worker = plane.state["tasks"][task]["worker"]
        ctx.check(stage == "ordinary" or worker == "capable", f"{stage} feature work only on the capable Linux worker")
        ctx.check(plane.state["tasks"][background]["worker"] in ("legacy", "capable", "desktop"),
                  "ordinary work keeps running")
        checkout = Path(plane.state["tasks"][task]["checkout"])
        _, links = tree_files(checkout, "HEAD")
        for path, oid in links.items():
            child = plane.state["sources"][source]["children"][sorted(links).index(path)]
            plane.retain(child, oid, task)
        ctx.equal(len(links), len(plane.state["sources"][source]["children"]), f"{stage} child pins")
        plane.edit(task, {f"{stage}.txt": "edited\n"}, f"{stage} change")
        plane.checkpoint(task)
        for name in (task, background):
            if plane.state["tasks"][name]["state"] == "running":
                if not plane.state["tasks"][name]["handles"]:
                    plane.edit(name, {f"{name}.txt": "done\n"}, "ordinary change")
                    plane.checkpoint(name)
                plane.finish(name)
                done += plane.state["tasks"][name]["state"] == "done"
    ctx.equal(done, 2 * len(order), "every stage's feature task and its ordinary neighbour published")
    ctx.check(all(t["worker"] != "desktop" or plane.stage_of(t["source"]) == "ordinary"
                  for t in plane.state["tasks"].values()), "Docker Desktop gets no feature work until its stage")
    ctx.equal(plane.state["overrides"].get("docker_desktop"), None, "the Desktop stage is never overridden")
    ctx.measure("overrides", plane.state["overrides"])
    ctx.measure("drill", plane.measurements())


def missing_access(ctx):
    plane = world(ctx)
    root = ctx.backend.case_root(ctx.case.name)
    remote, _ = upstream(root, "locked", {"README.md": "locked\n"}, lfs={"x.bin": ASSET_V1})
    plane.add_source("locked", remote, caps=(LFS,), granted=False)
    plane.add_worker("legacy", ())
    ordinary = plane.add_task("ordinary", "ordinary")
    waiting = plane.add_task("assets-waits-for-worker", "assets")
    plane.tick()
    ctx.equal(plane.state["tasks"][ordinary]["state"], "running", "ordinary work runs on an incompatible worker")
    ctx.equal(plane.state["tasks"][waiting]["hold"]["cause"], "feature_not_enabled", "no reader, no grants")
    plane.add_worker("capable", (LFS,))
    plane.enable("lfs", gate_doc(), drill=True)
    plane.add_worker("capable-2", (LFS,))
    locked = plane.add_task("locked-task", "locked")
    plane.tick()
    ctx.equal(plane.state["tasks"][waiting]["state"], "running", "the waiting task is picked up once a reader exists")
    hold = plane.state["tasks"][locked]["hold"]
    ctx.equal({k: hold[k] for k in ("source", "cause", "responsible_service")},
              {"source": "locked", "cause": "missing_grant", "responsible_service": "GitHub App installation"},
              "the hold names source, cause and service")
    ctx.check(hold["next_action"] and hold["last_change_at_ms"] is not None, "next action and last change")
    ctx.equal(plane.state["tasks"][locked]["attempts"], 0, "a missing grant spends no attempt")
    escalations = len(plane.state["escalations"])
    schedule = []
    for _ in range(14):
        plane.advance(RECHECK_MAX_MS)
        if plane.due(plane.state["tasks"][locked]):
            schedule.append(plane.state["tasks"][locked]["hold"]["checks"])
        plane.tick()
    hold = plane.state["tasks"][locked]["hold"]
    ctx.equal(hold["checks"], RECHECK_MAX_CHECKS, "scheduled rechecks stop at the bound")
    ctx.equal(hold["next_check_at_ms"], None, "no further scheduled recheck after the bound")
    ctx.equal(len(plane.state["escalations"]), escalations, "unchanged escalations are deduplicated")
    # Across a restart and a project revision: the hold survives, the notification rechecks it.
    plane = plane.restart()
    plane.bump_revision()
    ctx.check(plane.due(plane.state["tasks"][locked]), "a project revision rechecks the hold")
    plane.tick()
    ctx.equal(plane.state["tasks"][locked]["state"], "held", "still held without access")
    ctx.equal(len(plane.state["escalations"]), escalations, "a revision alone is not a new escalation")
    plane.set_grant("locked", True)
    plane.tick()
    task = plane.state["tasks"][locked]
    ctx.equal((task["state"], task["attempts"], task["budget"]), ("running", 1, 3),
              "eventual pickup with one attempt and an untouched budget")
    ctx.event("picked_up", task=locked, waited_ms=plane.state["metrics"]["wait_ms"][-1])
    # A publication that loses access retries only that operation, with current authority.
    plane.edit(locked, {"done.txt": "x\n"}, "locked change")
    plane.checkpoint(locked)
    plane.set_grant("locked", False)
    operation = plane.finish(locked)
    op = plane.state["operations"][operation]
    ctx.equal((op["state"], op["hold"]["cause"]), ("waiting", "missing_grant"), "publication waits on access")
    plane.advance(RECHECK_FIRST_MS)
    plane.tick()
    ctx.equal(op["calls"], 2, "the scheduled recheck retried only the publication")
    plane.set_grant("locked", True)
    plane.tick()
    ctx.equal((op["state"], plane.state["tasks"][locked]["attempts"]), ("published", 1),
              "published without another attempt")
    ctx.measure("escalations", plane.state["escalations"])
    ctx.measure("drill", plane.measurements())


def rollback_keeps_readers(ctx):
    plane = world(ctx, children=1, mixed=True)
    plane.add_worker("legacy", ())
    plane.add_worker("worker-one", (LFS, CHILD))
    plane.add_worker("worker-two", (LFS, CHILD))
    for stage in ("lfs", "mixed"):
        plane.enable(stage, gate_doc(), drill=True)
    task = plane.add_task("mixed-in-flight", "parent")
    run_until(ctx, plane, task, "running")
    plane.edit(task, {"wip.txt": "before rollback\n"}, "mixed edit", lfs={"design/logo.bin": ASSET_V2})
    handle = plane.checkpoint(task)
    cache = Path(plane.state["workers"]["worker-one"]["cache"]) / "parent.git"
    plane.rollback("lfs", "mixed")
    ctx.event("rolled_back", stages=["lfs", "mixed"])
    new = plane.add_task("mixed-after-rollback", "parent")
    ordinary = plane.add_task("ordinary-after-rollback", "ordinary")
    plane.tick()
    ctx.equal(plane.state["tasks"][new]["hold"]["cause"], "feature_not_enabled", "no new feature assignment")
    ctx.equal(plane.state["tasks"][new]["attempts"], 0, "the held task spends no attempt")
    ctx.equal(plane.state["tasks"][ordinary]["state"], "running", "ordinary work continues after rollback")
    ctx.check(cache.is_dir(), "worker caches are kept")
    # The in-flight checkpoint stays restorable on another worker: readers and handles are kept.
    checkout = Path(plane.handoff(task, "worker-two"))
    ctx.equal(hs.git(checkout, "rev-parse", "HEAD"), plane.state["handles"][handle]["head"], "resumed exactly")
    operation = plane.finish(task)
    ctx.equal(plane.state["operations"][operation]["state"], "published", "delivery still runs after rollback")
    plane.enable("lfs", gate_doc(), drill=True)
    plane.enable("mixed", gate_doc(), drill=True)
    plane.tick()
    ctx.equal(plane.state["tasks"][new]["state"], "running", "re-enabling picks the held task up")
    ctx.measure("drill", plane.measurements())


def unpublished_mixed(ctx, plane):
    """Worker one: an unpublished asset edit and its revert in a parent pinning child A at the
    child's old main, which then moves to an unrelated B upstream and in central custody."""
    for stage in ("lfs", "mixed"):
        plane.enable(stage, gate_doc(), drill=True)
    task = plane.add_task("mixed-work", "parent")
    run_until(ctx, plane, task, "running")
    checkout = Path(plane.state["tasks"][task]["checkout"])
    _, links = tree_files(checkout, "HEAD")
    child_a = links["deps/child1"]
    # The child is authorized and retained on its own: its own grant and handle at A.
    plane.retain("child1", child_a, task)
    child_files, _ = tree_files(plane.state["sources"]["child1"]["central"], child_a)
    intermediate = plane.edit(task, {}, "unpublished asset edit", lfs={"design/logo.bin": ASSET_V2})
    tip = plane.revert(task, intermediate)
    plane.checkpoint(task)
    root = ctx.backend.case_root(ctx.case.name)
    work = root / "upstream" / "child1.work"
    hs.git(work, "checkout", "--quiet", "--orphan", "rewritten")
    hs.commit(work, "Child B (unrelated)", {"child1.txt": "child revision B\n"})
    hs.git(work, "push", "--quiet", "--force", plane.state["sources"]["child1"]["upstream"], "HEAD:refs/heads/main")
    plane.sync("child1")
    ctx.check(hs.git(plane.state["sources"]["child1"]["central"], "rev-parse", "refs/heads/main") != child_a,
              "child main moved away from A")
    return task, intermediate, tip, child_a, child_files


def cold_restore(ctx):
    for with_sources in (True, False):
        ctx.backend.reset(ctx.case.name)
        plane = world(ctx, children=1, mixed=True)
        plane.add_worker("worker-one", (LFS, CHILD))
        plane.add_worker("worker-two", ())
        task, intermediate, tip, child_a, child_files = unpublished_mixed(ctx, plane)
        neighbour = plane.add_task("ordinary-consumer", "ordinary")
        plane.tick()
        plane.edit(neighbour, {"n.txt": "n\n"}, "ordinary")
        plane.checkpoint(neighbour)
        plane.finish(neighbour)
        plane.backup("drill-backup", plane.now + 86_400_000, sources=with_sources)
        problems = plane.verify_backup("drill-backup")
        # Release the task's consumers, then cache pressure and the sweep, both offline.
        plane.release("mixed-work")
        plane.offline(upstreams=["parent", "child1"], workers=["worker-one"])
        plane.cache_pressure()
        removed = plane.sweep()
        if not with_sources:
            ctx.check(problems and hs.sha256(ASSET_V2) in removed,
                      "without a backup reference the sweep removes the intermediate asset (negative control)")
            ctx.event("negative_control", problems=problems, removed=removed)
            continue
        ctx.equal(problems, [], "the backup covers database and sources")
        ctx.check(hs.sha256(ASSET_V2) not in removed, "the backup reference keeps the intermediate asset")
        plane.add_worker("cold", (LFS, CHILD))
        verified = plane.cold_restore("cold", "drill-backup")
        by_source = {}
        for item in verified.values():
            by_source.setdefault(item["source"], []).append(item)
        parent = next(i for i in by_source["parent"] if i["head"] == tip)
        ctx.check(hs.sha256(ASSET_V2) in parent["assets"] and hs.sha256(ASSET_V1) in parent["assets"],
                  "the cold worker verified the unpublished intermediate asset and the reverted one")
        checkout = Path(parent["checkout"])
        ctx.equal(pointers(checkout, tip)["design/logo.bin"][0], hs.sha256(ASSET_V1), "the reverted tip")
        ctx.equal(hs.git(checkout, "rev-parse", f"{tip}^"), intermediate, "the intermediate commit is retained")
        ctx.equal(parent["links"], {"deps/child1": child_a}, "the tip pins exactly child A")
        child = next(i for i in by_source["child1"] if i["head"] == child_a)
        ctx.equal(child["files"], child_files, "child A's files, byte for byte")
        ctx.equal(lfs_get(Path(child["checkout"]) / ".git/lfs/objects", hs.sha256(SHARED_ASSET), len(SHARED_ASSET)),
                  SHARED_ASSET, "child A's asset")
        # A corrupted central object fails the restore with its identity.
        oid = hs.sha256(ASSET_V2)
        path = plane.lfs / oid[:2] / oid[2:4] / oid
        good = path.read_bytes()
        path.write_bytes(good[:-1] + bytes([good[-1] ^ 1]))
        with_failure(ctx, lambda: plane.cold_restore("cold", "drill-backup"), oid)
        path.write_bytes(good)
        ctx.measure("drill", plane.measurements())


def final_backup_expiry(ctx):
    plane = world(ctx, children=1, mixed=True)
    plane.add_worker("worker-one", (LFS, CHILD))
    plane.add_worker("worker-two", (LFS, CHILD))
    task, intermediate, tip, child_a, _ = unpublished_mixed(ctx, plane)
    # Another live consumer: a second task holding the same child asset bytes.
    other = plane.add_task("other-consumer", "child1")
    run_until(ctx, plane, other, "running")
    other_handle = plane.retain("child1", child_a, other)
    plane.backup("early", plane.now + 1_000)
    plane.backup("final", plane.now + 2_000)
    plane.release(task)
    plane.offline(upstreams=["parent", "child1"])
    plane.cache_pressure()
    ctx.equal(plane.sweep(), [], "two live backups keep everything")
    plane.advance(1_500)
    ctx.equal(plane.sweep(), [], "the early expiry removes nothing the final backup holds")
    plane.advance(1_000)
    removed = plane.sweep()
    ctx.equal(removed, [hs.sha256(ASSET_V2)], "the final expiry removes only bytes no live consumer reaches")
    ctx.check(lfs_get(plane.lfs, hs.sha256(SHARED_ASSET), len(SHARED_ASSET)) is not None,
              "the other live consumer's bytes stay")
    ctx.equal(plane.check_range("child1", f"refs/aq/retain/{other_handle}", None, child_a), [],
              "the other consumer still restores")
    plane.root.joinpath(FIXTURE_MARK).unlink()
    with_refusal(ctx, plane.sweep, "not a disposable drill fixture")
    ctx.measure("drill", plane.measurements())


def with_refusal(ctx, action, text):
    try:
        action()
    except (Refused, hs.SelectionError) as error:
        ctx.check(text in str(error), f"refusal names {text!r}: {error}")
        return
    ctx.check(False, f"expected a refusal naming {text!r}")


def with_failure(ctx, action, text):
    try:
        action()
    except DrillError as error:
        ctx.check(text in str(error), f"failure names {text!r}: {error}")
        return
    ctx.check(False, f"expected a failure naming {text!r}")


CASES = [
    hs.Case("upgrade-backup-restore", upgrade_backup_restore, fixtures=("git",),
            description="verified database+source backup before upgrade; ordinary work continues; "
                        "the in-flight checkpoint resumes on another worker"),
    hs.Case("staged-rollout", staged_rollout, fixtures=("git",),
            description="readers first; ordinary, LFS, single child, six children, mixed in order"),
    hs.Case("missing-access", missing_access, fixtures=("git",),
            description="missing grant or incompatible worker holds only that work; bounded recheck, "
                        "deduplicated escalation, pickup without an extra attempt"),
    hs.Case("rollback-keeps-readers", rollback_keeps_readers, fixtures=("git",),
            description="rollback stops new feature grants; readers, handles, caches and delivery stay"),
    hs.Case("cold-restore", cold_restore, fixtures=("git",),
            description="restore on a cold worker after cleanup with the worker and upstream offline"),
    hs.Case("final-backup-expiry", final_backup_expiry, fixtures=("git",),
            description="the final backup expiry never removes another live consumer's bytes"),
]
FIXTURES = {"git": hs.Fixture("git", lambda: None if shutil.which("git") else "git is not installed")}


class DrillBackend:
    kind = "fixture"

    def __init__(self, work=None, keep=False):
        self.work = Path(work) if work else None
        self.keep = keep
        self.created = False

    def setup(self, defer):
        if self.work is None:
            self.work = Path(tempfile.mkdtemp(prefix="aq-rollout-"))
            self.created = True
        elif self.work.exists() and any(self.work.iterdir()):
            raise Refused(f"{self.work} is not empty; the drill only works in a new disposable directory")
        if self.created and not self.keep:
            defer(("remove drill work", lambda: shutil.rmtree(self.work)))

    def case_root(self, name):
        path = self.work / name
        path.mkdir(parents=True, exist_ok=True)
        return path

    def reset(self, name):
        shutil.rmtree(self.work / name, ignore_errors=True)

    def identities(self):
        return {"git": hs.git(Path.cwd(), "--version"), "mode": "fixture"}

    def diagnostics(self, case):
        return {"work": str(self.work / case)}


# Summary ------------------------------------------------------------------

def summary(drill=(), handoff=(), qualification=(), diagnostics=()):
    """One row per (metric, source): existing telemetry only, each marked real or synthetic."""
    rows = []

    def add(metric, value, source, kind):
        rows.append({"metric": metric, "value": value, "source": source, "kind": kind})

    for path in drill:
        record = json.loads(Path(path).read_text())
        for case in record.get("cases", []):
            m = case.get("measurements", {}).get("drill")
            if not m:
                continue
            where = f"{path}#{case['id']}"
            add("storage_bytes", m["storage_bytes"]["central"] + m["storage_bytes"]["workers"], where, "synthetic")
            add("cache_reuse", m["cache_reuse"], where, "synthetic")
            add("transfer_bytes", m["transfer_bytes"], where, "synthetic")
            add("peak_memory_kib", m["peak_rss_kib"], where, "synthetic")
            add("recovery_latency_ms", max(m["recovery_ms"], default=None), where, "synthetic")
            add("waits", {"count": len(m["wait_ms"]), "max_ms": max(m["wait_ms"], default=0)}, where, "synthetic")
            add("failed_handoffs", m["failed_handoffs"], where, "synthetic")
    for path in handoff:
        record = json.loads(Path(path).read_text())
        kind = "real" if record.get("backend") == "images" else "synthetic"
        failed = 0
        for case in record.get("cases", []):
            where = f"{path}#{case['id']}"
            m = case.get("measurements", {})
            failed += case.get("status") != "passed"
            store = sum(v for k, v in m.items() if k.endswith("_store_bytes") and isinstance(v, int))
            peak = [v for k, v in m.items() if k.endswith("_peak_memory_bytes") and isinstance(v, int)]
            if store:
                add("storage_bytes", store, where, kind)
            if peak:
                add("peak_memory_kib", max(peak) // 1024, where, kind)
            if isinstance(m.get("transfers"), dict):
                add("transfer_bytes", m["transfers"].get("bytes"), where, kind)
            add("recovery_latency_ms", case.get("duration_ms"), where, kind)
        add("failed_handoffs", failed, str(path), kind)
    for path in qualification:
        report = json.loads(Path(path).read_text())
        kind = "real" if report.get("mode") == "trusted" else "synthetic"
        for name, stage in (report.get("stages") or {}).items():
            m = (stage.get("evidence") or {}).get("measurements") or {}
            where = f"{path}#{name}"
            if "disk_bytes" in m:
                add("storage_bytes", m["disk_bytes"], where, kind)
            if "object_kib" in m:
                add("transfer_bytes", m["object_kib"] * 1024, where, kind)
            if "peak_rss_kib" in m:
                add("peak_memory_kib", m["peak_rss_kib"], where, kind)
            for key in ("restore_secs", "copyback_secs"):
                if key in m:
                    add("recovery_latency_ms", int(m[key] * 1000), where, kind)
    for path in diagnostics:
        document = json.loads(Path(path).read_text())
        waits = (document.get("delivery_dispatch") or {}).get("lfs_publication_waits") or []
        now = document.get("generated_at_ms")
        add("waits", {"count": len(waits), "max_ms": max((now - w["last_change_at_ms"] for w in waits
                                                          if now and w.get("last_change_at_ms")), default=0),
                      "causes": sorted({w.get("cause") for w in waits})}, str(path), "real")
    return {"schema": SCHEMA + "-summary", "rows": rows,
            "real_rows": sum(r["kind"] == "real" for r in rows),
            "synthetic_rows": sum(r["kind"] == "synthetic" for r in rows)}


# CLI ----------------------------------------------------------------------

def main(argv=None):
    global OVERRIDE_GATE
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    g = sub.add_parser("gate")
    g.add_argument("--candidate", required=True)
    g.add_argument("--commit")
    g.add_argument("--report-dir", required=True)
    g.add_argument("--require", action="append", default=[], help="exit 1 unless this stage is enabled")
    d = sub.add_parser("drill")
    d.add_argument("--backend", choices=("fixture", "images"), default="fixture")
    d.add_argument("--case", action="append", default=[])
    d.add_argument("--list", action="store_true")
    d.add_argument("--evidence-dir")
    d.add_argument("--work", help="a new empty directory (default: a temporary one, removed afterwards)")
    d.add_argument("--candidate", help="record this candidate's real gate decisions next to the drill overrides")
    d.add_argument("--report-dir")
    s = sub.add_parser("summary")
    s.add_argument("--drill-evidence", action="append", default=[])
    s.add_argument("--handoff-evidence", action="append", default=[])
    s.add_argument("--qualification-report", action="append", default=[])
    s.add_argument("--diagnostics", action="append", default=[])
    args = parser.parse_args(argv)
    try:
        if args.command == "gate":
            doc = gate(args.candidate, args.report_dir, args.commit)
            print(json.dumps(doc, indent=2, sort_keys=True))
            unknown = set(args.require) - STAGE_CAPS.keys()
            if unknown:
                raise Refused(f"unknown stages: {sorted(unknown)}")
            return 1 if any(decision(doc, stage) != "enable" for stage in args.require) else 0
        if args.command == "summary":
            print(json.dumps(summary(args.drill_evidence, args.handoff_evidence, args.qualification_report,
                                     args.diagnostics), indent=2, sort_keys=True))
            return 0
        if args.list:
            for case in CASES:
                print(f"{case.name}: {case.description}")
            return 0
        if args.backend == "images":
            if args.work or args.candidate or args.report_dir:
                raise Refused("the image drill owns its disposable stack and takes no gate overrides")
            import git_rollout_live

            evidence = Path(args.evidence_dir or tempfile.mkdtemp(prefix="aq-rollout-live-"))
            return git_rollout_live.run(args.case, evidence, ["scripts/git-rollout.py", *(argv or sys.argv[1:])])
        if args.candidate:
            OVERRIDE_GATE = gate(args.candidate, args.report_dir or ".")
        evidence = Path(args.evidence_dir or tempfile.mkdtemp(prefix="aq-rollout-evidence-"))
        runner = hs.Runner(CASES, FIXTURES, DrillBackend(args.work, keep=bool(args.work)), evidence,
                           require_all=not args.case, argv=["scripts/git-rollout.py", *(argv or sys.argv[1:])])
        runner.record.update(kind="git_rollout_drill", mode="fixture", gate=hs.sanitize(gate_doc()))
        status = runner.run(args.case)
        print(f"evidence: {evidence / 'evidence.json'} ({runner.record['outcome']}, "
              f"{runner.record.get('assertions', 0)} assertions)")
        return status
    except Refused as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
