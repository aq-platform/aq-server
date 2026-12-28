#!/usr/bin/env python3
"""L11 LFS delivery scenario with the official Git and Git LFS clients.

Every case runs real `git` and `git-lfs` processes against the disposable
authenticated smart-HTTP and LFS remote in `lfs_delivery_remote.py`. Pointer
bytes are read from Git (`cat-file blob`) independently of working content,
and every materialized file is compared with its independently computed
SHA-256 and length. The runner (X7's `handoff_scenarios.Runner`) refuses
empty or partial selections, cases without assertions and missing fixtures,
runs every teardown and writes sanitized evidence.

Cases:

  checkout-history      code-only commit keeps the pointer bytes, edit and
                        tip revert, offline checkout of every revision from
                        the attempt's own cache, fresh-client SHA-256/length
  custody-restore       upstream and worker one disconnected, retained
                        custody restarted, both versions restored on a clean
                        node with no upstream call
  shared-cache          concurrent attempts transfer a shared object once,
                        a warm attempt transfers zero but is still
                        authorized, a modified file leaves the cache and the
                        other attempt intact, a zero-exit pointer checkout
                        cannot start a build, an additional read-only source
  failure-recovery      denied grant, missing and corrupt objects, an
                        interrupted upload and a lost push reply preserve work
                        and the prior remote head; reconciliation across a
                        driver restart yields one ref transition, one
                        settlement and the dependent's pickup
  returned-review       a fresh client reads the PR head before merge, main
                        advances independently (clean merge builds the new
                        bytes) and then with a conflicting asset edit (both
                        digests retained, publication refused), a clean
                        resolution publishes with the normal checks

Scope: this is client and remote evidence. It does not run the AQ server,
the packaged worker or central aq-git; see docs/operations/lfs-delivery-scenario.md.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import resource
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid

import handoff_scenarios as hs
import lfs_custody_fixture as asset
import lfs_delivery_remote as remote_fixture

ATTRIBUTES_PATH = "design/.gitattributes"
CODE_PATH = "src/build.py"
BUILD_OUTPUT = "build/asset.json"
SECONDARY_PATH = asset.SECONDARY_PATH
POINTER = re.compile(rb"version https://git-lfs\.github\.com/spec/v1\noid sha256:([0-9a-f]{64})\nsize ([0-9]+)\n")
# The sandbox "build": reads the asset through the filesystem and records
# what it saw. It never runs unless every inventory entry is materialized.
BUILD_SOURCE = ('import hashlib, json, pathlib\n'
                'data = pathlib.Path("design/brand logo.bin").read_bytes()\n'
                'out = pathlib.Path("build/asset.json")\n'
                'out.parent.mkdir(exist_ok=True)\n'
                'out.write_text(json.dumps({"sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}))\n')


def main_edit():
    """An independent edit of the same asset on main (the conflicting side)."""
    return asset.versions()[0] + b"main edit"


def resolved_bytes():
    return asset.versions()[1] + b"\nresolved with main edit"


class BuildRefused(hs.ScenarioError):
    pass


class PublicationRefused(hs.ScenarioError):
    pass


# Official clients ----------------------------------------------------------

class Client:
    """One attempt's checkout. Its credential reaches Git only through its process environment."""

    def __init__(self, backend, name, grant, *, storage=None):
        self.backend = backend
        self.name = name
        self.grant = grant
        self.home = backend.work / "clients" / name
        self.checkout = self.home / "checkout"
        self.storage = Path(storage) if storage else self.home / "lfs-storage"
        self.home.mkdir(parents=True)

    def env(self, extra=None, *, skip_smudge=False):
        config = [("http.extraHeader", self.grant.header()), ("lfs.storage", str(self.storage)),
                  ("lfs.locksverify", "false"), ("lfs.transfer.maxretries", "1"),
                  ("lfs.transfer.maxretrydelay", "0"), ("lfs.concurrenttransfers", "1"),
                  ("filter.lfs.clean", "git-lfs clean -- %f"), ("filter.lfs.smudge", "git-lfs smudge -- %f"),
                  ("filter.lfs.process", "git-lfs filter-process"), ("filter.lfs.required", "true"),
                  ("init.defaultBranch", "main"), ("core.hooksPath", str(self.backend.hooks))]
        env = remote_fixture.clean_env({
            "PATH": os.pathsep.join([str(self.backend.lfs_dir), os.environ.get("PATH", os.defpath)]),
            "HOME": str(self.home), "GIT_LFS_SKIP_SMUDGE": "1" if skip_smudge else "0",
            "GIT_AUTHOR_NAME": "AQ LFS Delivery Fixture", "GIT_AUTHOR_EMAIL": "fixture@invalid",
            "GIT_COMMITTER_NAME": "AQ LFS Delivery Fixture", "GIT_COMMITTER_EMAIL": "fixture@invalid",
            "GIT_CONFIG_COUNT": str(len(config)), **{f"GIT_CONFIG_KEY_{i}": key for i, (key, _) in enumerate(config)},
            **{f"GIT_CONFIG_VALUE_{i}": value for i, (_, value) in enumerate(config)}})
        env.update(extra or {})
        return env

    def git(self, *args, check=True, cwd=None, raw=False, **options):
        return self.backend.run([self.backend.git, *args], cwd=cwd or self.checkout, env=self.env(**options),
                                check=check, raw=raw, label=f"{self.name}: git {args[0]}")

    def clone(self, repository, *, branch="main", skip_smudge=False):
        args = ["clone", "--quiet", "--branch", branch, self.backend.remote.url(repository), str(self.checkout)]
        return self.git(*args, cwd=self.home, skip_smudge=skip_smudge)

    def write(self, path, data):
        target = self.checkout / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data if isinstance(data, bytes) else data.encode())

    def commit(self, message, *paths):
        self.git("add", "--", *(paths or ["."]))
        self.git("commit", "--quiet", "-m", message)
        return self.head()

    def head(self, revision="HEAD"):
        return self.git("rev-parse", "--verify", revision + "^{commit}").strip()

    def blob(self, revision, path):
        return self.git("cat-file", "blob", f"{revision}:{path}", raw=True)

    def blob_oid(self, revision, path):
        return self.git("rev-parse", f"{revision}:{path}").strip()

    def materialized(self, path=asset.PATH):
        return asset.facts((self.checkout / path).read_bytes())

    def cached(self, sha):
        return self.storage / "objects" / sha[:2] / sha[2:4] / sha


def inventory(client, revision="HEAD"):
    """The LFS inventory of one exact revision: path, mode, Git blob OID, SHA-256 and length.

    Read from Git objects only (tree, attributes and raw pointer blobs), never
    from the working tree, so a stale or pointer-only checkout cannot hide.
    """
    tree = client.git("ls-tree", "-r", "-z", "--full-tree", revision, raw=True).split(b"\0")
    entries = []
    for line in filter(None, tree):
        meta, path = line.split(b"\t", 1)
        mode, kind, oid = meta.decode().split()
        path = path.decode()
        if kind != "blob":
            continue
        attribute = client.git("check-attr", "--source", revision, "filter", "--", path).strip()
        if not attribute.endswith(": filter: lfs"):
            continue
        found = POINTER.fullmatch(client.blob(revision, path))
        if not found:
            raise hs.ScenarioError(f"{path}: LFS-tracked blob is not a canonical pointer")
        entries.append({"path": path, "mode": mode, "blob": oid, "sha256": found[1].decode(),
                        "size": int(found[2])})
    return {"revision": client.head(revision), "entries": entries,
            "inventory_sha256": hashlib.sha256(hs.canonical(entries)).hexdigest()}


def sandbox_build(client, found):
    """Start the build only when every inventory entry is materialized with its exact bytes."""
    if client.git("ls-files", "-u").strip():
        raise BuildRefused("unresolved merge entries")
    for entry in found["entries"]:
        path = client.checkout / entry["path"]
        data = path.read_bytes() if path.is_file() else b""
        if POINTER.fullmatch(data):
            raise BuildRefused(f"{entry['path']}: the checkout left a Git LFS pointer")
        if asset.facts(data) != {"sha256": entry["sha256"], "size": entry["size"]}:
            raise BuildRefused(f"{entry['path']}: materialized bytes differ from the inventory")
    client.backend.run([sys.executable, "-I", CODE_PATH], cwd=client.checkout, env=remote_fixture.clean_env(),
                       label=f"{client.name}: sandbox build")
    return json.loads((client.checkout / BUILD_OUTPUT).read_text())


def authorize(backend, grant, repository, entries, operation="download"):
    """The remote's batch decision for exact objects, made on every use, cached or not."""
    body = json.dumps({"operation": operation, "transfers": ["basic"], "objects": [
        {"oid": entry["sha256"], "size": entry["size"]} for entry in entries]}).encode()
    request = urllib.request.Request(backend.remote.url(repository) + "/info/lfs/objects/batch", body, headers={
        "Content-Type": remote_fixture.LFS_JSON, "Accept": remote_fixture.LFS_JSON,
        "Authorization": grant.header().split(": ", 1)[1]})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            objects = json.loads(response.read())["objects"]
    except urllib.error.HTTPError as error:
        return error.code, []
    return 200, objects


class SharedCache:
    """One node's content-addressed LFS store shared by its concurrent attempts.

    A first transfer of an object happens once under the store's lock; later
    attempts reuse it. Each use is still authorized by the remote first.
    """

    def __init__(self, root):
        self.root = Path(root)
        self.root.mkdir(parents=True)
        self.lock_path = self.root / ".fetch.lock"
        self.lock_path.touch()

    def materialize(self, client, repository):
        found = inventory(client)
        status, objects = authorize(client.backend, client.grant, repository, found["entries"])
        if status != 200 or any("error" in item for item in objects):
            raise BuildRefused(f"{client.name}: object authorization refused ({status})")
        transferred = []
        with open(self.lock_path) as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                missing = [entry for entry in found["entries"] if not client.cached(entry["sha256"]).is_file()]
                if missing:
                    client.git("lfs", "fetch", "origin", found["revision"])
                    transferred = [entry["sha256"] for entry in missing]
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
        client.git("lfs", "checkout")
        return found, transferred


# Durable publication journal ----------------------------------------------

class Publication:
    """Publish one candidate once, reconciling an unknown push outcome from remote evidence.

    The journal is a file, so a new instance after a restart resumes the same
    operation. The ref update is a compare-and-swap (`--force-with-lease`) on
    the expected destination head, and Git LFS uploads every newly reachable
    object (pre-push hook) before Git sends the ref update.
    """

    def __init__(self, journal):
        self.journal = Path(journal)
        self.state = json.loads(self.journal.read_text()) if self.journal.exists() else {"operations": {}}

    def save(self):
        partial = self.journal.with_suffix(".partial")
        partial.write_text(json.dumps(self.state, sort_keys=True))
        partial.replace(self.journal)

    UNREADABLE = "unreadable"

    def remote_head(self, client, target):
        """The destination's actual head, or UNREADABLE when the remote gives no evidence."""
        found = client.git("ls-remote", "origin", target, check=False)
        if found.returncode:
            return self.UNREADABLE
        out = found.stdout.decode().split()
        return out[0] if out else None

    def publish(self, client, operation_id, candidate, target, expected_old, *, lost_after_dispatch=False):
        """`lost_after_dispatch` ends this driver instance right after the push returns, before it
        reads any remote evidence: the process loss that leaves the operation dispatched."""
        operations = self.state["operations"]
        entry = operations.setdefault(operation_id, {"candidate": candidate, "target": target,
                                                     "expected_old": expected_old, "state": "intent",
                                                     "dispatches": 0, "settlements": 0, "outcomes": []})
        if (entry["candidate"], entry["target"], entry["expected_old"]) != (candidate, target, expected_old):
            raise PublicationRefused("operation identity reused for a different publication")
        if entry["state"] == "settled":
            entry["outcomes"].append("replayed_settled")
            self.save()
            return entry
        if entry["state"] == "dispatched":
            observed = self.remote_head(client, target)
            if observed == candidate:
                return self.settle(entry, "reconciled_from_remote")
            if observed == self.UNREADABLE:
                entry["outcomes"].append("remote_unreadable")
                self.save()
                raise PublicationRefused(f"{target}: no remote evidence yet; the operation stays dispatched")
            if observed != expected_old:
                entry["outcomes"].append("remote_moved")
                self.save()
                raise PublicationRefused(f"{target} moved to {observed}; candidate needs re-evaluation")
        entry["state"] = "dispatched"
        entry["dispatches"] += 1
        self.save()
        lease = f"--force-with-lease={target}:{expected_old or ''}"
        result = client.git("push", "--porcelain", lease, "origin", f"{candidate}:{target}", check=False)
        if lost_after_dispatch:
            raise PublicationRefused("driver lost after dispatch; the operation stays dispatched")
        if result.returncode == 0:
            return self.settle(entry, "pushed")
        observed = self.remote_head(client, target)
        if observed == candidate:
            return self.settle(entry, "reconciled_after_lost_reply")
        # The ref provably did not move: the push was refused before its
        # update and may be dispatched again. Otherwise the outcome stays
        # unknown until remote evidence settles it.
        entry["outcomes"].append("refused" if observed == expected_old else "unknown")
        if observed == expected_old:
            entry["state"] = "intent"
        self.save()
        raise PublicationRefused(f"push of {candidate} to {target} did not complete ({result.returncode}): "
                                 + hs.sanitize(result.stderr.decode(errors="replace")[-300:]))

    def settle(self, entry, outcome):
        entry["state"] = "settled"
        entry["settlements"] += 1
        entry["outcomes"].append(outcome)
        self.save()
        return entry


# Backend -------------------------------------------------------------------

class ClientBackend:
    kind = "official_clients"

    def __init__(self, *, git="git", lfs=None, evidence_dir=None):
        self.git = shutil.which(git) or git
        self.lfs = Path(lfs or shutil.which("git-lfs") or "git-lfs")
        self.lfs_dir = self.lfs.resolve().parent
        self.evidence_dir = evidence_dir
        self.work = None
        self.remote = None
        self.commands = []
        self.versions = {}
        self.issued = set()

    def run(self, argv, *, label, cwd=None, env=None, check=True, raw=False):
        started = time.monotonic()
        result = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=300)
        self.commands.append({"label": label, "exit": result.returncode,
                              "ms": int((time.monotonic() - started) * 1000)})
        if check and result.returncode:
            raise hs.ScenarioError(f"{label} exited {result.returncode}: "
                                   + hs.sanitize(result.stderr.decode(errors="replace")[-600:]))
        if not check:
            return result
        return result.stdout if raw else result.stdout.decode()

    def setup(self, defer):
        self.work = Path(tempfile.mkdtemp(prefix="aq-lfs-delivery-"))
        defer(("remove fixture work directory", lambda: shutil.rmtree(self.work, ignore_errors=True)))
        self.hooks = self.work / "hooks"
        self.hooks.mkdir()
        # The official pre-push hook body (`git lfs install` writes the same),
        # shared by every client through core.hooksPath.
        hook = self.hooks / "pre-push"
        hook.write_text('#!/bin/sh\nexec git lfs pre-push "$@"\n')
        hook.chmod(0o755)
        self.versions = {
            "git": self.run([self.git, "--version"], label="git version").strip(),
            "git_lfs": self.run([str(self.lfs), "version"], label="git-lfs version").strip(),
            "git_sha256": hs.sha256(Path(self.git).resolve().read_bytes()),
            "git_lfs_sha256": hs.sha256(self.lfs.resolve().read_bytes()),
            "python": sys.version.split()[0],
        }
        self.start_remote()
        defer(("stop the disposable remote", self.stop_remote))

    def start_remote(self):
        self.remote = self.track(remote_fixture.Remote(self.work / "remote", git=self.git)).start()

    def track(self, remote):
        """Remember every credential a remote issues, to prove none reaches the evidence."""
        issue = remote.grant

        def grant(*args, **kwargs):
            issued = issue(*args, **kwargs)
            self.issued.update({issued.credential, issued.header().split(" ", 2)[2]})
            return issued
        remote.grant = grant
        return remote

    def stop_remote(self):
        if self.remote is not None:
            self.remote.stop()

    def seed(self, repository, files, *, message="Plain base"):
        """A fresh repository on the remote, seeded by its own writer."""
        self.remote.create(repository)
        seeder = Client(self, f"seed-{repository}-{uuid.uuid4().hex[:8]}",
                        self.remote.grant("seeder-" + repository, write=[repository]))
        seeder.git("init", "--quiet", str(seeder.checkout), cwd=seeder.home)
        seeder.git("remote", "add", "origin", self.remote.url(repository))
        for path, data in files.items():
            seeder.write(path, data)
        head = seeder.commit(message)
        seeder.git("push", "--quiet", "origin", "HEAD:refs/heads/main")
        return seeder, head

    def identities(self):
        return {"versions": self.versions, "commands": self.commands,
                "scenario_sources": {name: hs.sha256((hs.ROOT / "scripts" / name).read_bytes())
                                     for name in ("lfs-delivery-scenario.py", "lfs_delivery_remote.py",
                                                  "lfs_custody_fixture.py")}}

    def diagnostics(self, case):
        snapshot = self.remote.snapshot() if self.remote else {}
        return {"remote": {"online": bool(self.remote and self.remote.online), **snapshot},
                "last_commands": self.commands[-12:]}

    def peak_memory_kib(self):
        return resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss

    def storage(self, **paths):
        return {name: hs.directory_bytes(path) for name, path in paths.items()}


def base_files():
    return {"README.md": "L11 LFS delivery fixture.\n", CODE_PATH: BUILD_SOURCE,
            ATTRIBUTES_PATH: asset.ATTRIBUTES}


def expect_pointer(ctx, client, revision, data, message):
    ctx.equal(client.blob(revision, asset.PATH), asset.pointer(data), message + ": raw Git pointer bytes")


def verify_checkout(ctx, client, data, message):
    ctx.equal(client.materialized(), asset.facts(data), message + ": materialized SHA-256 and length")
    expect_pointer(ctx, client, "HEAD", data, message)


def record_costs(ctx, backend, started, **paths):
    # Largest resident set of any official client process this run has waited for so far.
    ctx.measure("peak_child_rss_kib", backend.peak_memory_kib())
    ctx.measure("storage_bytes", backend.storage(**paths))
    ctx.measure("remote_counts", backend.remote.snapshot()["counts"])
    ctx.measure("case_ms", int((time.monotonic() - started) * 1000))


# Cases ---------------------------------------------------------------------

def checkout_history(ctx):
    b = ctx.backend
    started = time.monotonic()
    repo = "history-" + uuid.uuid4().hex[:8]
    _, base = b.seed(repo, base_files())
    worker = Client(b, "history-worker", b.remote.grant("history-worker", write=[repo]))
    worker.clone(repo)
    first, second = asset.versions()
    worker.write(asset.PATH, first)
    revisions = {"revision-1": worker.commit("Add the tracked asset")}
    verify_checkout(ctx, worker, first, "first asset")
    pointer_blob = worker.blob_oid("HEAD", asset.PATH)
    worker.write(CODE_PATH, BUILD_SOURCE + "# code-only change\n")
    revisions["code-only"] = worker.commit("Code-only change", CODE_PATH)
    ctx.equal(worker.blob_oid("HEAD", asset.PATH), pointer_blob, "code-only commit keeps the pointer blob")
    expect_pointer(ctx, worker, "HEAD", first, "code-only commit")
    worker.write(asset.PATH, second)
    revisions["revision-2"] = worker.commit("Edit the asset: revision 2")
    worker.git("revert", "--no-edit", "HEAD")
    revisions["revert"] = worker.head()
    verify_checkout(ctx, worker, first, "tip revert")
    found = inventory(worker)
    ctx.equal([{k: e[k] for k in ("path", "mode", "sha256", "size")} for e in found["entries"]],
              [{"path": asset.PATH, "mode": "100644", **asset.facts(first)}], "inventory names the exact entry")
    ctx.equal(found["entries"][0]["blob"], pointer_blob, "inventory carries the Git blob OID")
    task_ref = "refs/heads/aq/history"
    publication = Publication(b.work / "history-journal.json")
    publication.publish(worker, str(uuid.uuid4()), revisions["revert"], task_ref, None)
    ctx.equal(b.remote.head(repo, "refs/heads/main"), base, "task branch publication leaves main unchanged")
    for data in (first, second):
        ctx.check(b.remote.stored(repo, asset.facts(data)["sha256"]),
                  "the intermediate and final objects are both on the remote before review")
    ctx.equal(b.remote.transfers("uploads", repo, asset.facts(first)["sha256"]), 1,
              "the reverted-to object uploads once")
    # Offline: every historical revision checks out from the attempt's own cache.
    b.remote.stop()
    offline = {}
    for label, revision in revisions.items():
        worker.git("checkout", "--quiet", revision)
        data = second if label == "revision-2" else first
        verify_checkout(ctx, worker, data, f"offline {label}")
        offline[label] = worker.materialized()
    ctx.event("offline_history_checked", revisions=revisions, materialized=offline)
    b.remote.start()
    # Fresh official clients read the published history.
    timings = {}
    for label, revision in revisions.items():
        fresh = Client(b, "history-fresh-" + label, b.remote.grant("history-fresh-" + label, read=[repo]))
        clock = time.monotonic()
        fresh.clone(repo, branch="aq/history")
        fresh.git("checkout", "--quiet", revision)
        timings[label] = int((time.monotonic() - clock) * 1000)
        data = second if label == "revision-2" else first
        verify_checkout(ctx, fresh, data, f"fresh clone {label}")
    ctx.measure("fresh_clone_ms", timings)
    ctx.event("fresh_clients_verified", revisions=revisions, objects=[asset.facts(d) for d in (first, second)])
    record_costs(ctx, b, started, worker=worker.home, remote=b.remote.root)


def custody_restore(ctx):
    """Retained custody: a mirror that fetched every object while the upstream was reachable."""
    b = ctx.backend
    started = time.monotonic()
    repo = "custody-" + uuid.uuid4().hex[:8]
    b.seed(repo, base_files())
    worker = Client(b, "custody-worker-one", b.remote.grant("custody-worker-one", write=[repo]))
    worker.clone(repo)
    first, second = asset.versions()
    worker.write(asset.PATH, first)
    revisions = {"revision-1": worker.commit("Add the tracked asset")}
    worker.write(asset.PATH, second)
    revisions["revision-2"] = worker.commit("Edit the asset: revision 2")
    worker.git("revert", "--no-edit", "HEAD")
    revisions["revert"] = worker.head()
    worker.git("push", "--quiet", "origin", "HEAD:refs/heads/aq/custody")
    # Central custody fetches every reachable object of the task ref.
    custody = b.track(remote_fixture.Remote(b.work / "custody", git=b.git))
    ctx.defer("stop custody remote", custody.stop)
    (custody.root / "lfs" / repo).mkdir(parents=True)
    keeper = Client(b, "custody-keeper", b.remote.grant("custody-keeper", read=[repo]))
    keeper.git("clone", "--quiet", "--mirror", b.remote.url(repo), str(custody.root / f"{repo}.git"),
               cwd=keeper.home)
    keeper.git("lfs", "fetch", "--all", "origin", cwd=custody.root / f"{repo}.git")
    for data in (first, second):
        sha = asset.facts(data)["sha256"]
        held = keeper.cached(sha)
        ctx.equal(asset.facts(held.read_bytes()), asset.facts(data), "custody holds the exact object")
        target = custody.object_path(repo, sha)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(held, target)
    upstream_before = b.remote.snapshot()["counts"]
    # Disconnect the upstream and worker one, restart custody from retained state.
    b.remote.stop()
    shutil.rmtree(worker.home)
    ctx.check(not worker.home.exists(), "worker one's checkout and cache are gone")
    custody.start()
    custody.stop()
    custody.start()
    ctx.event("upstream_and_worker_one_offline", custody_restarted=True)
    restored = {}
    clean = Client(b, "custody-clean-node", custody.grant("clean-node", read=[repo]))
    ctx.equal(hs.directory_bytes(clean.home), 0, "clean node starts without cached objects")
    clock = time.monotonic()
    clean.git("clone", "--quiet", "--branch", "aq/custody", custody.url(repo), str(clean.checkout), cwd=clean.home)
    for label in ("revision-2", "revert", "revision-1"):
        clean.git("checkout", "--quiet", revisions[label])
        data = second if label == "revision-2" else first
        verify_checkout(ctx, clean, data, f"clean node {label}")
        restored[label] = {"revision": revisions[label], **clean.materialized()}
    ctx.measure("restore_ms", int((time.monotonic() - clock) * 1000))
    ctx.equal({data: custody.transfers("downloads", repo, asset.facts(data)["sha256"]) for data in (first, second)},
              {first: 1, second: 1},
              "each retained version downloads once to the clean node")
    ctx.check(not b.remote.online, "the upstream stayed offline")
    ctx.equal(b.remote.snapshot()["counts"], upstream_before, "no upstream call during restore")
    ctx.event("retained_versions_restored", versions=restored)
    b.remote.start()
    record_costs(ctx, b, started, clean_node=clean.home, custody=custody.root)


def shared_cache(ctx):
    b = ctx.backend
    started = time.monotonic()
    repo = "shared-" + uuid.uuid4().hex[:8]
    secondary = "reference-" + uuid.uuid4().hex[:8]
    first = asset.versions()[0]
    files = {**base_files(), asset.PATH: first}
    b.seed(repo, files)
    _, secondary_head = b.seed(secondary, {ATTRIBUTES_PATH: asset.ATTRIBUTES,
                                           SECONDARY_PATH: asset.secondary_bytes()}, message="Read-only reference")
    sha = asset.facts(first)["sha256"]
    seeded = b.remote.transfers("downloads", repo, sha)
    cache = SharedCache(b.work / "node-cache")
    attempts = [Client(b, f"shared-attempt-{i}", b.remote.grant(f"shared-attempt-{i}", write=[repo],
                                                                read=[secondary]), storage=cache.root)
                for i in (1, 2)]
    for attempt in attempts:
        attempt.clone(repo, skip_smudge=True)
        ctx.check(POINTER.fullmatch((attempt.checkout / asset.PATH).read_bytes()) is not None,
                  "a zero-exit skip-smudge clone leaves the pointer")
    # A zero-exit checkout that left a pointer cannot start a build.
    try:
        sandbox_build(attempts[0], inventory(attempts[0]))
        ctx.check(False, "a pointer checkout started a build")
    except BuildRefused as error:
        ctx.check("pointer" in str(error), "pointer checkout refused before the build")
    ctx.check(not (attempts[0].checkout / BUILD_OUTPUT).exists(), "the refused build produced nothing")
    barrier = threading.Barrier(len(attempts))

    def first_use(client):
        barrier.wait()
        clock = time.monotonic()
        found, transferred = cache.materialize(client, repo)
        return found, transferred, int((time.monotonic() - clock) * 1000)

    with ThreadPoolExecutor(len(attempts)) as pool:
        concurrent = list(pool.map(first_use, attempts))
    ctx.equal(sorted(len(t) for _, t, _ in concurrent), [0, 1], "one concurrent attempt transferred the object")
    ctx.equal(b.remote.transfers("downloads", repo, sha) - seeded, 1, "the shared object downloads once")
    for client, (found, _, _) in zip(attempts, concurrent, strict=True):
        ctx.equal(sandbox_build(client, found), asset.facts(first), f"{client.name} builds the exact bytes")
    batches = b.remote.requests("batch_download", repo)
    warm = Client(b, "shared-attempt-warm", b.remote.grant("shared-attempt-warm", read=[repo]), storage=cache.root)
    warm.clone(repo, skip_smudge=True)
    clock = time.monotonic()
    found, transferred = cache.materialize(warm, repo)
    warm_ms = int((time.monotonic() - clock) * 1000)
    ctx.equal(transferred, [], "warm attempt transfers nothing")
    ctx.equal(b.remote.transfers("downloads", repo, sha) - seeded, 1, "zero warm transfers")
    ctx.check(b.remote.requests("batch_download", repo) > batches, "the warm attempt was still authorized")
    ctx.equal(sandbox_build(warm, found), asset.facts(first), "warm attempt builds the exact bytes")
    ctx.measure("transfers", {"first": {"downloads": 1, "ms": max(ms for _, t, ms in concurrent if t)},
                              "warm": {"downloads": 0, "ms": warm_ms}})
    # A warm cache never bypasses authority.
    denied = Client(b, "shared-attempt-revoked", b.remote.grant("shared-attempt-revoked", read=[repo]),
                    storage=cache.root)
    denied.clone(repo, skip_smudge=True)
    b.remote.revoke(denied.grant)
    try:
        cache.materialize(denied, repo)
        ctx.check(False, "a revoked grant used the warm cache")
    except BuildRefused as error:
        ctx.check("403" in str(error), "revoked grant refused despite a warm cache")
    ctx.check(POINTER.fullmatch((denied.checkout / asset.PATH).read_bytes()) is not None,
              "the refused attempt materialized nothing")
    # Modify one attempt's file: the cache and the other attempt stay intact.
    edited = first + b"attempt one only"
    attempts[0].write(asset.PATH, edited)
    attempts[0].commit("Attempt one edits its copy")
    ctx.equal(asset.facts(attempts[0].cached(sha).read_bytes()), asset.facts(first), "cache object intact")
    ctx.equal(attempts[1].materialized(), asset.facts(first), "the other attempt's file is intact")
    ctx.equal(warm.materialized(), asset.facts(first), "the warm attempt's file is intact")
    # The additional authorized source is readable and never writable by this grant.
    reader = attempts[1]
    other = Client(b, "shared-secondary-read", reader.grant)
    other.clone(secondary)
    ctx.equal(other.materialized(SECONDARY_PATH), asset.facts(asset.secondary_bytes()),
              "additional read-only source materializes its exact bytes")
    ctx.equal(other.blob("HEAD", SECONDARY_PATH), asset.pointer(asset.secondary_bytes()),
              "additional source raw pointer bytes")
    other.write(SECONDARY_PATH, asset.secondary_bytes() + b"edit")
    other.commit("Attempt to edit the read-only source")
    refused = other.git("push", "origin", "HEAD:main", check=False)
    ctx.check(refused.returncode != 0, "a read-only source cannot be published")
    ctx.equal(b.remote.head(secondary, "refs/heads/main"), secondary_head, "read-only source head unchanged")
    ctx.event("shared_cache_checked", first_transfer_ms=max(ms for _, t, ms in concurrent if t), warm_ms=warm_ms,
              object=asset.facts(first))
    record_costs(ctx, b, started, node_cache=cache.root, remote=b.remote.root)


def failure_recovery(ctx):
    b = ctx.backend
    started = time.monotonic()
    repo = "faults-" + uuid.uuid4().hex[:8]
    first, second = asset.versions()
    _, base = b.seed(repo, {**base_files(), asset.PATH: first})
    task_ref = "refs/heads/aq/faults"
    worker = Client(b, "faults-worker", b.remote.grant("faults-worker", write=[repo]))
    worker.clone(repo)
    worker.write(asset.PATH, second)
    candidate = worker.commit("Edit the asset: revision 2")
    second_sha = asset.facts(second)["sha256"]
    journal = b.work / "faults-journal.json"
    operation = str(uuid.uuid4())

    def preserved(message):
        ctx.equal(worker.head(), candidate, message + ": local work preserved")
        ctx.equal(asset.facts(worker.cached(second_sha).read_bytes()), asset.facts(second),
                  message + ": local object preserved")
        ctx.equal(b.remote.head(repo, task_ref), None, message + ": prior remote head preserved")
        ctx.equal(b.remote.head(repo, "refs/heads/main"), base, message + ": main unchanged")

    # Denied grant.
    b.remote.revoke(worker.grant)
    try:
        Publication(journal).publish(worker, operation, candidate, task_ref, None)
        ctx.check(False, "revoked grant published")
    except PublicationRefused:
        ctx.check(True, "revoked grant refused")
    preserved("denied grant")
    b.remote.restore(worker.grant)
    # Interrupted object upload: no ref update without the object.
    b.remote.fault(interrupt_uploads=2)
    try:
        Publication(journal).publish(worker, operation, candidate, task_ref, None)
        ctx.check(False, "interrupted upload published")
    except PublicationRefused:
        ctx.check(True, "interrupted upload refused")
    ctx.check(b.remote.transfers("interrupted_uploads", repo, second_sha) >= 1, "upload was actually interrupted")
    ctx.check(not b.remote.stored(repo, second_sha), "no partial object stored")
    preserved("interrupted upload")
    b.remote.fault(interrupt_uploads=0)
    # Lost reply after the remote accepted the ref; the driver "restarts".
    b.remote.fault(lose_push_replies=1)
    try:
        Publication(journal).publish(worker, operation, candidate, task_ref, None, lost_after_dispatch=True)
        ctx.check(False, "a lost reply settled before any remote evidence")
    except PublicationRefused:
        ctx.check(True, "the lost reply leaves the outcome unknown")
    ctx.equal(json.loads(journal.read_text())["operations"][operation]["state"], "dispatched",
              "the durable journal records the dispatched operation")
    ctx.equal(b.remote.head(repo, task_ref), candidate, "the remote accepted the ref before the reply was lost")
    packs = b.remote.requests("receive_packs", repo)
    restarted = Publication(journal)
    entry = restarted.publish(worker, operation, candidate, task_ref, None)
    ctx.equal(entry["outcomes"][-1], "reconciled_from_remote", "the restarted driver settles from remote evidence")
    ctx.equal(b.remote.requests("receive_packs", repo), packs, "reconciliation pushes nothing again")
    ctx.event("push_reply_lost_reconciled", outcomes=entry["outcomes"], dispatches=entry["dispatches"])
    replay = Publication(journal).publish(worker, operation, candidate, task_ref, None)
    ctx.equal(entry["settlements"], 1, "one settlement")
    ctx.equal(replay["settlements"], 1, "replay after restart adds no settlement")
    ctx.equal(len(b.remote.ref_transitions(repo, task_ref)), 1, "one accepted ref transition")
    ctx.equal(b.remote.transfers("uploads", repo, second_sha), 1, "the object uploaded once")
    ctx.measure("publication_journal", entry)
    # Subsequent pickup: a dependent attempt starts from the published head.
    dependent = Client(b, "faults-dependent", b.remote.grant("faults-dependent", read=[repo]))
    dependent.clone(repo, branch="aq/faults")
    ctx.equal(dependent.head(), candidate, "dependent picks up the published result")
    verify_checkout(ctx, dependent, second, "dependent")
    # Missing and corrupt upstream objects never produce a buildable checkout.
    for kind in ("missing", "corrupt"):
        b.remote.fault(**{kind: {second_sha}})
        probe = Client(b, f"faults-{kind}", b.remote.grant(f"faults-{kind}", read=[repo]))
        probe.clone(repo, branch="aq/faults", skip_smudge=True)
        pulled = probe.git("lfs", "pull", "origin", check=False)
        ctx.check(pulled.returncode != 0, f"{kind} object fails the official client")
        try:
            sandbox_build(probe, inventory(probe))
            ctx.check(False, f"{kind} object started a build")
        except BuildRefused:
            ctx.check(True, f"{kind} object cannot start a build")
        ctx.check(not probe.cached(second_sha).is_file(), f"{kind} object never entered the cache")
        b.remote.fault(**{kind: set()})
        ctx.equal(b.remote.head(repo, task_ref), candidate, f"{kind} object leaves the published head")
    record_costs(ctx, b, started, worker=worker.home, remote=b.remote.root)


def returned_review(ctx):
    b = ctx.backend
    started = time.monotonic()
    repo = "review-" + uuid.uuid4().hex[:8]
    first, second = asset.versions()
    seeder, base = b.seed(repo, {**base_files(), asset.PATH: first})
    pr_ref = "refs/heads/aq/review"
    journal = Publication(b.work / "review-journal.json")
    worker = Client(b, "review-worker-one", b.remote.grant("review-worker-one", write=[repo]))
    worker.clone(repo)
    worker.write(asset.PATH, second)
    head = worker.commit("Edit the asset: revision 2")
    journal.publish(worker, str(uuid.uuid4()), head, pr_ref, None)
    reviewer = Client(b, "review-fresh-pr-head", b.remote.grant("review-fresh-pr-head", read=[repo]))
    reviewer.clone(repo, branch="aq/review")
    verify_checkout(ctx, reviewer, second, "fresh client reads the PR head before merge")
    ctx.equal(b.remote.head(repo, "refs/heads/main"), base, "PR head read before any merge")
    ctx.event("returned_for_revision", pr_head=head)
    # Main advances with an independent edit.
    maintainer = Client(b, "review-main", b.remote.grant("review-main", write=[repo]))
    maintainer.clone(repo)
    maintainer.write("README.md", "L11 LFS delivery fixture, advanced on main.\n")
    main_one = maintainer.commit("Independent edit on main")
    maintainer.git("push", "--quiet", "origin", "HEAD:main")

    def cold_resume(name):
        client = Client(b, name, b.remote.grant(name, write=[repo]))
        ctx.equal(hs.directory_bytes(client.home), 0, f"{name} starts without a cache")
        client.clone(repo, branch="aq/review")
        client.git("fetch", "--quiet", "origin", "main")
        return client

    clean = cold_resume("review-cold-clean")
    clean.git("merge", "--no-edit", "--quiet", "FETCH_HEAD")
    merged = inventory(clean)
    ctx.equal([(e["path"], e["sha256"], e["size"]) for e in merged["entries"]],
              [(asset.PATH, *asset.facts(second).values())], "fresh inventory for the actual merge")
    ctx.equal(sandbox_build(clean, merged), asset.facts(second), "nonconflicting return builds the new bytes")
    ctx.check((clean.checkout / "README.md").read_text().endswith("advanced on main.\n"), "merge includes main")
    journal.publish(clean, str(uuid.uuid4()), merged["revision"], pr_ref, head)
    head = merged["revision"]
    fresh = Client(b, "review-fresh-merged", b.remote.grant("review-fresh-merged", read=[repo]))
    fresh.clone(repo, branch="aq/review")
    verify_checkout(ctx, fresh, second, "fresh client after the clean merge")
    # Main advances again with a conflicting edit to the same asset.
    maintainer.git("pull", "--quiet", "--ff-only", "origin", "main")
    maintainer.write(asset.PATH, main_edit())
    main_two = maintainer.commit("Conflicting asset edit on main")
    maintainer.git("push", "--quiet", "origin", "HEAD:main")
    conflict = cold_resume("review-cold-conflict")
    merge = conflict.git("merge", "--no-edit", "FETCH_HEAD", check=False)
    ctx.check(merge.returncode != 0, "conflicting asset edit stops the merge")
    stages = {}
    for line in conflict.git("ls-files", "-u", "-z", "--", asset.PATH, raw=True).split(b"\0"):
        if line:
            meta, _ = line.split(b"\t", 1)
            _, oid, stage = meta.decode().split()
            found = POINTER.fullmatch(conflict.git("cat-file", "blob", oid, raw=True))
            stages[stage] = {"sha256": found[1].decode(), "size": int(found[2])}
    ctx.equal(stages.get("2"), asset.facts(second), "task-side digest retained")
    ctx.equal(stages.get("3"), asset.facts(main_edit()), "main-side digest retained")
    conflict.git("lfs", "fetch", "origin", "FETCH_HEAD", "HEAD")
    for data in (second, main_edit()):
        ctx.equal(asset.facts(conflict.cached(asset.facts(data)["sha256"]).read_bytes()), asset.facts(data),
                  "both object versions retained with exact bytes")
    try:
        sandbox_build(conflict, inventory(conflict))
        ctx.check(False, "an unresolved conflict started a build")
    except BuildRefused:
        ctx.check(True, "unresolved conflict cannot build")
    ctx.equal(b.remote.head(repo, pr_ref), head, "no unintended publication while conflicted")
    ctx.event("conflict_retained", digests=stages, pr_head=head, main=main_two)
    # A clean resolution publishes with the normal checks.
    conflict.write(asset.PATH, resolved_bytes())
    conflict.git("add", "--", asset.PATH)
    conflict.git("commit", "--quiet", "--no-edit")
    resolved = inventory(conflict)
    ctx.equal(sandbox_build(conflict, resolved), asset.facts(resolved_bytes()), "resolution builds its bytes")
    journal.publish(conflict, str(uuid.uuid4()), resolved["revision"], pr_ref, head)
    final = Client(b, "review-fresh-resolved", b.remote.grant("review-fresh-resolved", read=[repo]))
    final.clone(repo, branch="aq/review")
    verify_checkout(ctx, final, resolved_bytes(), "fresh client reads the resolved PR head")
    ctx.check(final.git("merge-base", "--is-ancestor", main_two, "HEAD", check=False).returncode == 0,
              "the resolved head contains current main")
    # The protected merge: main moves only by fast-forward to the checked head.
    journal.publish(conflict, str(uuid.uuid4()), resolved["revision"], "refs/heads/main", main_two)
    landed = Client(b, "review-fresh-main", b.remote.grant("review-fresh-main", read=[repo]))
    landed.clone(repo)
    verify_checkout(ctx, landed, resolved_bytes(), "fresh client reads merged main")
    ctx.equal(len(b.remote.ref_transitions(repo, "refs/heads/main")), 4, "seed, two main edits and one merge")
    ctx.equal(main_one in landed.git("rev-list", "HEAD"), True, "merged main keeps the independent edit")
    record_costs(ctx, b, started, remote=b.remote.root)


CASES = [
    hs.Case("checkout-history", checkout_history, fixtures=("git", "git-lfs")),
    hs.Case("custody-restore", custody_restore, fixtures=("git", "git-lfs")),
    hs.Case("shared-cache", shared_cache, fixtures=("git", "git-lfs")),
    hs.Case("failure-recovery", failure_recovery, fixtures=("git", "git-lfs")),
    hs.Case("returned-review", returned_review, fixtures=("git", "git-lfs")),
]


def fixtures(git, lfs):
    def tool(path, name):
        def check():
            found = shutil.which(path) if path else None
            return None if found else f"{name} not found"
        return check
    return {"git": hs.Fixture("git", tool(git, "git")), "git-lfs": hs.Fixture("git-lfs", tool(lfs, "git-lfs"))}


def main(argv=None, backend=None):
    argv = sys.argv if argv is None else argv
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--case", action="append", default=[])
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--require-all", action="store_true", help="fail unless every case is selected (CI)")
    parser.add_argument("--git", default="git")
    parser.add_argument("--git-lfs", default=shutil.which("git-lfs"))
    parser.add_argument("--evidence-dir", type=Path, default=os.environ.get("AQ_LFS_DELIVERY_EVIDENCE_DIR"))
    args = parser.parse_args(argv[1:])
    if args.list:
        for case in CASES:
            print(case.name)
        return 0
    evidence = args.evidence_dir or Path(tempfile.mkdtemp(prefix="aq-lfs-delivery-evidence-"))
    backend = backend or ClientBackend(git=args.git, lfs=args.git_lfs, evidence_dir=evidence)
    runner = hs.Runner(CASES, fixtures(args.git, args.git_lfs), backend, evidence,
                       require_all=args.require_all, argv=argv)
    runner.record["kind"] = "lfs_delivery_clients"
    status = runner.run(args.case)
    record = runner.record
    path = evidence / "evidence.json"
    if any(secret in path.read_text() for secret in backend.issued if secret):
        # Never keep evidence holding a credential; the run cannot pass.
        record = {"schema_version": 1, "kind": "lfs_delivery_clients", "outcome": "failed",
                  "error": "a generated credential reached the evidence", "cases": []}
        path.write_text(json.dumps(record, indent=2) + "\n")
        status = 1
    print(f"lfs-delivery: {record['outcome']} ({record.get('assertions', 0)} assertions)"
          + (f": {record['error']}" if record.get("error") else ""), file=sys.stderr if status else sys.stdout)
    for case in record["cases"]:
        print(f"  {case['id']}: {case['status']} ({case['assertions']} assertions, {case['duration_ms']} ms)"
              + (f": {case['error']}" if case.get("error") else ""))
    print(f"lfs-delivery: evidence {evidence / 'evidence.json'}", flush=True)
    return status


if __name__ == "__main__":
    sys.exit(main())
