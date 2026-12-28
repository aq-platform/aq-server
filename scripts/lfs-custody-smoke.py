#!/usr/bin/env python3
"""Pre-publication LFS checkpoint case on X7's disposable native-worker stack.

This case exercises unpublished history, coordinated server process loss and a
cold successor's head materialization, and a separately authorized read-only
asset retained by two independent backups.
"""
import base64
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
import uuid

import handoff_scenarios as hs
import handoff_stack as stack
import lfs_custody_fixture as asset

smoke = stack.load("handoff_smoke", "handoff-smoke.py")
BASE_FILES = {**hs.PLAIN_BASE, asset.MARKER: "Unpublished LFS custody fixture.\n"}
# Qualify this sibling's environment and harness for LFS before generating any
# content-addressed definition. The worker still advertises only features its
# own installed-runtime probe proves; X7's ordinary configuration is unchanged.
def profiled_with_capabilities(*features):
    return ("import json,sys; sys.path.insert(0,sys.argv[1]); import profiled; "
            f"profiled.CAPABILITIES.extend([{{'id': feature, 'version': 1}} for feature in {features!r}]); "
            "print(json.dumps(getattr(profiled,sys.argv[2])()))")


PROFILED_LFS = profiled_with_capabilities("lfs_v1")


def scoped_processes(roots):
    """Live fixture processes by private executable/argument paths, never by name."""
    prefixes = tuple(str(Path(root)) + "/" for root in roots)
    processes = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        try:
            fields = (entry / "stat").read_text().rsplit(")", 1)[1].split()
            if fields[0] == "Z":
                continue
            paths = [os.readlink(entry / "exe"), *(entry / "cmdline").read_bytes().decode(errors="replace").split("\0")]
            processes[int(entry.name)] = (int(fields[1]), fields[19], any(path.startswith(prefixes) for path in paths))
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
    owned = {pid for pid, (_, _, matches) in processes.items() if matches}
    while True:
        children = {pid for pid, (parent, _, _) in processes.items() if parent in owned} - owned
        if not children:
            return [(pid, processes[pid][1]) for pid in sorted(owned)]
        owned.update(children)


def reap_fixture_processes(roots, retained=()):
    """After service/sandbox teardown, end any retained Git/session guards too."""
    found = set(retained) | set(scoped_processes(roots))
    killed = 0
    for pid, incarnation in found:
        try:
            current = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
            if current == incarnation:
                os.kill(pid, signal.SIGKILL)
                killed += 1
        except (FileNotFoundError, ProcessLookupError):
            pass
    deadline = time.monotonic() + 10
    def retained_live():
        for pid, incarnation in found:
            try:
                fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
                if fields[0] != "Z" and fields[19] == incarnation:
                    return True
            except (FileNotFoundError, ProcessLookupError):
                pass
        return False

    while scoped_processes(roots) or retained_live():
        if time.monotonic() >= deadline:
            raise hs.ScenarioError("fixture descendants remain after process cleanup")
        time.sleep(.01)
    return {"forced_fixture_processes": killed, "remaining": 0}


def state_scope_holders(state_root):
    """Each process with a descriptor open on a slot's `current` directory (the
    native state scope the worker flocks), and whether that descriptor's file has a
    flock. When a slot's recovery reports "native state scope already owned", this
    names the process that holds the scope."""
    root = Path(state_root)
    scopes = {}
    for path in sorted([*root.glob("slots/*/current"), *root.glob("nodes/*/slots/*/current")]):
        try:
            found = path.stat()
        except OSError:
            continue
        scopes[(found.st_dev, found.st_ino)] = str(path)
    holders = {path: [] for path in scopes.values()}
    if not scopes:
        return holders
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            descriptors = list((entry / "fd").iterdir())
        except OSError:
            continue
        for fd in descriptors:
            try:
                found = os.stat(fd)
                scope = scopes.get((found.st_dev, found.st_ino))
                if scope is None:
                    continue
                info = (entry / "fdinfo" / fd.name).read_text()
                fields = (entry / "stat").read_text().rsplit(")", 1)[1].split()
                command = (entry / "cmdline").read_bytes().decode(errors="replace").split("\0")
            except OSError:
                continue
            holders[scope].append({"pid": int(entry.name), "ppid": int(fields[1]), "fd": int(fd.name),
                                   "flock": any(line.startswith("lock:") and " FLOCK " in line
                                                for line in info.splitlines()),
                                   "command": [part for part in command if part][:4]})
    return holders


def recovery_events(log_text, limit=40):
    """The first slot attempt/recovery failures in a node log. The diagnostics tail
    keeps only the last bytes, after the first failure has scrolled away."""
    marks = ("attempt failed", "recovery failed", "slot held", "already owned", "could not stay up",
             "stopped submission", "salvage")
    return [line[:600] for line in log_text.splitlines() if any(mark in line for mark in marks)][:limit]


def native_config(document, runtime, repositories):
    """Explicit worktree publication; the vendored managed driver omits node_git."""
    if document.get("node_git") is not None:
        raise hs.ScenarioError("expected the unchanged X7 managed native template")
    document["node_git"] = {
        "repositories": str(repositories), "git": str(runtime / "git-runtime/bin/git"),
        "author_name": "AQ LFS Custody Fixture", "author_email": "fixture@invalid",
        "command_timeout_ms": 60000, "push_attempts": 3, "retry_delay_ms": 100,
    }
    return document


def secondary_policy(text, policy):
    """Keep generated definitions, bump the source-policy owner revision."""
    profiled = stack.load("lfs_profiled", "profiled.py")
    config = tomllib.loads(text)["profiled_execution"]
    previous = "projects = " + profiled.toml_value(config["projects"])
    if text.count(previous) != 1:
        raise hs.ScenarioError("generated profiled projects changed shape")
    old = f"[profiled_execution]\nrevision = {config['revision']}\n"
    if text.count(old) != 1:
        raise hs.ScenarioError("generated profiled revision changed shape")
    return text.replace(previous, "projects = " + profiled.toml_value([*config["projects"], policy])).replace(
        old, f"[profiled_execution]\nrevision = {config['revision'] + 1}\n")


class ImageBackend(stack.ImageBackend):
    profiled_code = PROFILED_LFS

    def __init__(self, crash_point="none", **kwargs):
        super().__init__(**kwargs)
        self.crash_point = crash_point
        self.worker_gate = None
        self.crash_evidence = None
        # Keep delivery enrollment in this disposable driver's configuration;
        # no product failure switches and no changes to the regular X7 case.
        prepare = self.dev.prepare

        def configured():
            value = prepare()
            vault = Path(value["AQ_VAULT_DIR"])
            config = vault / "config.toml"
            previous = config.read_text()
            updated = previous + self.delivery_config()
            playbooks = vault / "playbooks.toml"
            if playbooks.exists():
                retained = playbooks.read_text()
                if not retained.startswith(previous):
                    raise hs.ScenarioError("settlement configuration lost its generated prefix")
                playbooks.write_text(updated + retained[len(previous):])
            config.write_text(updated)
            return value

        self.dev.prepare = configured

    def delivery_config(self):
        return ('\n[delivery]\n'
                'git_http_socket = "/run/aq-git/lfs-boundary.sock"\n'
                f'project_allowlist = ["{self.dev.PROJECT}"]\n')

    def stack_env(self):
        return {**super().stack_env(), "AQ_STACK_D1": "0", "AQ_DEV_REPLACE_OPERATOR_SECTION": "1",
                "AQ_GIT_HTTP_SOCKET": "/run/aq-git/git-http.sock"}

    def identities(self):
        return {**super().identities(), "scenario": "lfs-custody/v1", "crash_point": self.crash_point,
                "scenario_sources": {name: stack.sha_file(hs.ROOT / "scripts" / name) for name in
                                     ("lfs-custody-smoke.py", "lfs_custody_fixture.py", "lfs_custody_gate.py")}}

    def diagnostics(self, case):
        found = super().diagnostics(case)
        found["process_loss"] = self.crash_evidence
        found["state_scope_holders"] = {name: state_scope_holders(node.state_root)
                                        for name, node in self.nodes.items()}
        found["recovery_events"] = {}
        for name in self.nodes:
            log = self.logs / f"node-{name}.log"
            if log.exists():
                found["recovery_events"][name] = recovery_events(log.read_text(errors="replace"))
        for name in ("peer_control", "worker_control"):
            control = getattr(self, name, None)
            if control:
                try:
                    found[name] = self.http(control)[1]
                except (hs.ScenarioError, OSError):
                    found[name] = {"unavailable": True}
        return found

    def start_stack(self):
        super().start_stack()
        override = self.work / "compose.lfs-boundary.yaml"
        # Reuse the built server image's Python, and the disposable Git socket
        # volume. No socket from the host or production service is mounted.
        override.write_text("services:\n  lfs-boundary:\n" +
                            f"    image: {self.prepared['AQ_SERVER_IMAGE']}\n" +
                            "    user: '10001:10001'\n" +
                            "    entrypoint: [python3, /fixture/gate.py, --listen, "
                            "'unix:/run/aq-git/lfs-boundary.sock', --upstream, "
                            "'unix:/run/aq-git/git-http.sock', --control-host, '0.0.0.0']\n" +
                            "    ports: ['127.0.0.1::8099']\n    networks: [edge]\n    volumes:\n" +
                            f"      - {hs.ROOT / 'scripts/lfs_custody_gate.py'}:/fixture/gate.py:ro\n" +
                            "      - dev_git_run:/run/aq-git\n")
        self.compose_overrides.append(override)
        self.compose("up", "-d", "--no-build", "lfs-boundary", label="lfs-boundary-up")
        port = self.compose("port", "lfs-boundary", "8099", label="lfs-boundary-port").strip().rsplit(":", 1)[1]
        self.peer_control = "http://127.0.0.1:" + port
        self.wait("peer boundary controller", lambda: self.gate_state(self.peer_control), 60)
        ready = self.work / "worker-boundary.json"
        self.worker_gate = subprocess.Popen(
            [sys.executable, str(hs.ROOT / "scripts/lfs_custody_gate.py"), "--listen", "127.0.0.1:0",
             "--upstream", self.worker_url, "--control-port", "0", "--ready-file", str(ready)],
            start_new_session=True)
        found = self.wait("worker boundary controller", lambda: json.loads(ready.read_text()) if ready.exists() else None, 60)
        self.worker_url = "http://127.0.0.1:" + str(found["proxy"][1])
        self.worker_control = "http://127.0.0.1:" + str(found["control"][1])

    def gate_state(self, control):
        try:
            return self.http(control)[1]
        except (OSError, urllib.error.URLError) as error:
            raise hs.ScenarioError("boundary controller is not ready") from error

    def teardown(self):
        roots = [root for root in (self.work, *self.runtime_roots) if root is not None]
        retained = scoped_processes(roots)
        try:
            super().teardown()
        finally:
            if self.worker_gate and self.worker_gate.poll() is None:
                os.killpg(self.worker_gate.pid, signal.SIGTERM)
                self.worker_gate.wait()
            self.ids["fixture_process_cleanup"] = reap_fixture_processes(roots, retained)
            for node in self.nodes.values():
                if node.process:
                    node.process.wait()

    def interrupt_server(self, attempt):
        control = self.worker_control if self.crash_point == "receipt-recorded" else self.peer_control

        def reached():
            snapshot = self.http(control)[1]
            return snapshot if any(event["event"] == "reached" for event in snapshot["events"]) else None
        reached = self.wait("real " + self.crash_point + " boundary", reached, stack.RUNNING_S)
        before = self.imports(attempt)
        self.compose("kill", "-s", "SIGKILL", "server", label="lfs-server-process-loss")
        self.http(control + "/finish", {"abort": True})
        self.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "300", "server",
                     label="lfs-server-restart")
        self.crash_evidence = {"point": self.crash_point, "boundary": reached, "before": before}

    def arm(self):
        if self.crash_point == "none":
            return
        worker = self.crash_point == "receipt-recorded"
        control = self.worker_control if worker else self.peer_control
        rule = {"suffix": "/checkpoint" if worker else "/aq-lfs/candidate",
                "point": "request" if self.crash_point == "pre-acceptance" else "response",
                "accepted_only": self.crash_point != "pre-acceptance"}
        self.http(control + "/arm", rule)

    def seed(self):
        super().seed()
        # The plain frozen source has the selector, but no tracked LFS asset.
        self.seed_base = self.upstream_base(BASE_FILES, "Plain LFS custody base")

    def git_rpc(self, repository, operation, params, *, mutate=False, generation=1):
        request = {"protocol_version": 1, "request_id": str(uuid.uuid4()), "operation": operation,
                   "repository_id": repository,
                   "expected_binding_generation": 0 if operation == "repo.register" else generation,
                   "params": params, "deadline_ms": 60000}
        if mutate:
            request["operation_id"] = str(uuid.uuid4())
        raw = self.compose("exec", "-T", "aq-git", "aq-git", "--socket", "/run/aq-git/central.sock",
                           "--input", "-", "--json", "request", input=json.dumps(request) + "\n",
                           label="secondary-" + operation)
        reply = json.loads(raw)
        if reply.get("ok") is not True or reply.get("request_id") != request["request_id"]:
            raise hs.ScenarioError("disposable Git refused " + operation)
        return reply["result"]

    def configure_execution(self):
        super().configure_execution()
        self.secondary = self.seed_read_only()

    def cache_fixture_asset(self, workspace, content):
        sha = asset.facts(content)["sha256"]
        cached = str(Path(workspace["path"]) / ".git/lfs/objects" / sha[:2] / sha[2:4] / sha)
        self.compose("exec", "-T", "aq-git", "python3", "-c",
                     "import base64,pathlib,sys; p=pathlib.Path(sys.argv[1]); "
                     "p.parent.mkdir(parents=True,exist_ok=True); p.write_bytes(base64.b64decode(sys.stdin.buffer.read()))",
                     cached, input=base64.b64encode(content).decode(), label="fixture-checkpoint-cache")

    def seed_read_only(self):
        """The shipped real-peer checkpoint fixture, scoped to a new repository.

        Only this independent source is bootstrapped here. Parent delivery
        bytes must still enter through the worker's verified-range exchange.
        """
        repository, project = str(uuid.uuid4()), str(uuid.uuid4())
        upstream = "/var/lib/aq/remotes/secondary.git"
        script = stack.base_script({"design/.gitattributes": asset.ATTRIBUTES,
                                    asset.SECONDARY_PATH: asset.pointer(asset.secondary_bytes()).decode()},
                                   "Read-only secondary asset", create=True).replace(stack.UPSTREAM, upstream)
        head = self.compose("exec", "-T", "aq-git", "sh", "-s", input=script,
                            label="secondary-upstream").strip().splitlines()[-1]
        self.git_rpc(repository, "repo.register", {"binding": {
            "identity": "lfs-secondary-" + repository, "mode": "central", "remote_url": upstream,
            "allow_file_transport": True, "allowed_refs": ["refs/heads/main"],
            "allowed_targets": ["refs/heads/main"]}}, mutate=True)
        self.git_rpc(repository, "repo.sync", {"refs": ["refs/heads/main"]}, mutate=True)
        oid = {"algorithm": "sha1", "hex": head}
        workspace = self.git_rpc(repository, "workspace.create", {"base": oid}, mutate=True)
        # workspace.checkpoint ingests the checkout's real LFS cache, exactly
        # as L9a's setup_lfs fixture does. It verifies the bytes itself.
        content = asset.secondary_bytes()
        self.cache_fixture_asset(workspace, content)
        saved = self.git_rpc(repository, "workspace.checkpoint", {
            "workspace_id": workspace["workspace_id"], "expected_generation": 1,
            "expected_head": oid, "quiescent": True, "mode": "head"}, mutate=True)
        if saved["source"] != oid:
            raise hs.ScenarioError("secondary checkpoint changed the selected revision")
        self.git_rpc(repository, "workspace.retire", {
            "workspace_id": workspace["workspace_id"], "expected_generation": saved["workspace_generation"],
            "expected_head": oid, "quiescent": True}, mutate=True)
        _, current = self.http(self.server + "/api/projects/" + self.dev.PROJECT)
        binding = json.loads(json.dumps(current["binding"]))
        binding.update(project_id=project, repository_id=repository, name="Read-only LFS fixture")
        binding["ceilings"]["permissions"].append({"operation": "workspace.share.read",
                                                   "scope_reference": "project:" + self.dev.PROJECT})
        self.http(self.server + "/api/projects/" + project, {
            "operation_id": str(uuid.uuid4()), "expected_revision": 0, "binding": binding})
        path = self.base / "intelligence.toml"
        path.write_text(secondary_policy(path.read_text(), {
                         "project_id": project, "enabled": True, "priority": 0,
                         "source": {"kind": "immutable", "object": {"format": "sha1", "hex": head}},
                         "retention_handle": saved["retention_handle"]}))
        self.prepared = self.dev.prepare()
        self.compose("up", "-d", "--no-build", "--force-recreate", "--wait", "--wait-timeout", "300", "server",
                     label="server-with-secondary")
        # Remove the secondary remote too when the parent upstream is blocked.
        return {"repository_id": repository, "project_id": project, "head": head, "upstream": upstream,
                "binding_generation": 1, **asset.facts(content)}

    def task(self, repo, title, blocked_by=None):
        task = super().task(repo, title, blocked_by)
        # Graph's explicit task project is required by the workspace owner API.
        _, node = self.http(self.graph_url("/nodes/" + task), token=self.graph_token())
        node = node.get("node", node)
        self.mutate("lfs-project-" + task, "scope the disposable source request", [{
            "op": "update_node", "id": task, "expected_version": node["version"],
            "patch": {"metadata": {**node.get("metadata", {}), "aq:project_id": self.dev.PROJECT}}}])
        self.http(f"{self.server}/api/projects/{self.dev.PROJECT}/tasks/{task}/workspace",
                  {"target_project_id": self.secondary["project_id"], "access": "read"})
        return task

    def object_request(self, worker, url):
        node = self.nodes[worker["name"]]
        request = urllib.request.Request(self.worker_url + url,
                                         headers={"Authorization": "Bearer " + node.credential})
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                return response.status, response.read(len(asset.secondary_bytes()) + 4096)
        except urllib.error.HTTPError as error:
            return error.code, error.read(4096)

    def secondary_access(self, worker, attempt, primary):
        source = self.secondary
        prefix = f"/v1/git/grants/{attempt['attempt_id']}/workspaces/lfs"
        node = self.nodes[worker["name"]]
        granted, _ = self.http(f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}",
                               token=node.credential, expected=None)
        read_only, _ = self.http(self.worker_url + f"{prefix}/{source['repository_id']}/checkpoint", {
            "operation_id": str(uuid.uuid4()), "binding_generation": source["binding_generation"],
            "base": source["head"], "head": primary["head"]}, token=node.credential, expected=None)
        read, content = self.object_request(worker,
            f"{prefix}/{source['repository_id']}/{source['sha256']}/object"
            f"?binding_generation={source['binding_generation']}&checkout_head={source['head']}&size={source['size']}")
        return {"primary_grant": granted, "secondary_checkpoint": read_only, "read": read,
                "pointer_matches": self.blob(source, source["head"], asset.SECONDARY_PATH)
                == asset.pointer(asset.secondary_bytes()),
                "materialized": asset.facts(content)}

    def backup_secondary(self, ctx, task, first, second, *, expire=False):
        """Drop caches and all non-backup secondary handles, using Git owners.

        Two backup pins alone must serve the secondary object, and releasing
        either backup repeatedly must leave the other pin usable. The normal
        server sweep owns releasing backup pins; no SQL or clock is mutated.
        """
        source = self.secondary
        endpoint = self.server + "/api/source-retention/lfs-backups"
        backups = [str(uuid.uuid4()), str(uuid.uuid4())]
        backup_lifetimes = (120_000, 240_000) if expire else (3_600_000, 3_600_000)
        for backup, lifetime in zip(backups, backup_lifetimes, strict=True):
            ctx.defer("release secondary backup " + backup,
                      lambda backup=backup: self.http(f"{endpoint}/{backup}/release", {}))
            request = {"backup_id": backup, "operation_id": str(uuid.uuid4()), "task_id": task,
                       "expires_at_ms": int(time.time() * 1000) + lifetime}
            _, captured = self.http(endpoint, request)
            ctx.equal(self.http(endpoint, request)[1], captured, "backup capture replay is exact")
            references = [r for r in captured["references"] if r["repository_id"] == source["repository_id"]]
            ctx.check(bool(references), "backup captures the read-only secondary source")
            for reference in references:
                ctx.equal(reference["objects"], [{key: source[key] for key in ("sha256", "size")}],
                          "backup retains exact secondary bytes")
        pins = self.rows("SELECT json_build_object('backup',backup_id,'handle',pin_handle) "
                         "FROM lfs_backup_references WHERE task_id=:'p0' AND repository_id=:'p1'",
                         task, source["repository_id"], label="secondary-backup-pins")
        ctx.equal({p["backup"] for p in pins}, set(backups), "two independent secondary backup consumers")
        ctx.equal(len({p["handle"] for p in pins}), len(pins), "backup consumers have distinct handles")
        ctx.check(all(p["handle"] for p in pins), "real Git backup handles")
        for worker in (first, second):
            self.quiesce(worker)
            # The services and their sandbox descendants have stopped. Delete
            # only their isolated fixture cache; retained central state stays.
            self.run(["rm", "-rf", "--", worker["repositories"], self.store(worker)],
                     label="secondary-cold-" + worker["name"])
            ctx.equal(hs.directory_bytes(worker["repositories"]), 0, "worker Git cache removed")
            ctx.equal(hs.directory_bytes(self.store(worker)), 0, "worker native cache removed")
        self.compose("exec", "-T", "aq-git", "rm", "-rf", "--", source["upstream"], source["upstream"] + ".offline",
                     label="secondary-upstream-offline")
        keep = {p["handle"] for p in pins}
        handles = self.git_rpc(source["repository_id"], "retention.inspect", {"limit": 1000})
        ctx.equal(handles.get("next_after"), None, "all secondary consumer handles enumerated")
        released = []
        for handle in handles["handles"]:
            if handle["state"] == "active" and handle["id"] not in keep:
                self.git_rpc(source["repository_id"], "retention.release", {
                    "handle_id": handle["id"], "expected_generation": handle["generation"],
                    "refs": handle["refs"], "reason": "disposable secondary consumer ended"}, mutate=True)
                released.append(handle["id"])
        ctx.check(bool(released), "original secondary source consumers released")
        for backup in backups:
            _, restored = self.http(f"{endpoint}/{backup}/restore", {})
            self.verify_secondary_backup(ctx, restored)
        if not expire:
            for _ in range(2):
                self.http(f"{endpoint}/{backups[0]}/release", {})
        # Wait on durable state from the real periodic cleanup loop, rather
        # than guessing its schedule or invoking a test-only collection API.
        self.wait("first secondary backup pin released by cleanup",
                  lambda: all(self.git_rpc(source["repository_id"], "retention.inspect", {"handle_id": p["handle"]})
                              ["state"] == "released" for p in pins if p["backup"] == backups[0]), stack.HANDOFF_S)
        if expire:
            swept = self.git_rpc(source["repository_id"], "maintenance", {"kind": "lfs"}, mutate=True)
            ctx.equal(swept["removed_objects"], 0, "first expiry cannot sweep bytes held by the final backup")
        self.compose("stop", "aq-git", label="secondary-git-clean-stop")
        self.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "300", "aq-git",
                     label="secondary-git-restart")
        _, restored = self.http(f"{endpoint}/{backups[1]}/restore", {})
        self.verify_secondary_backup(ctx, restored)
        final = self.git_rpc(source["repository_id"], "retention.inspect", {"limit": 1000})
        ctx.equal({h["id"] for h in final["handles"] if h["state"] == "active"},
                  {p["handle"] for p in pins if p["backup"] == backups[1]},
                  "only the final secondary backup consumer remains")
        ctx.event("secondary_final_backup_restored", source=source, backup_id=backups[1],
                  released_consumers=released, cache_bytes=[hs.directory_bytes(w["repositories"]) for w in (first, second)])
        if expire:
            self.wait("final secondary backup pin expired and released by cleanup",
                      lambda: all(self.git_rpc(source["repository_id"], "retention.inspect", {"handle_id": p["handle"]})
                                  ["state"] == "released" for p in pins), stack.HANDOFF_S)
            for backup in backups:
                status, _ = self.http(f"{endpoint}/{backup}/restore", {}, expected=None)
                ctx.equal(status, 404, "expired backup has no live reference")
            swept = self.git_rpc(source["repository_id"], "maintenance", {"kind": "lfs"}, mutate=True)
            ctx.equal(swept["removed_objects"], 1, "final expiry makes the unreferenced secondary object collectable")
            ctx.event("secondary_backup_pins_expired", backups=backups, swept=swept["removed_objects"])

    def verify_secondary_backup(self, ctx, restored):
        references = [r for r in restored["restored"] if r["repository_id"] == self.secondary["repository_id"]]
        ctx.check(bool(references), "backup restores the secondary source after cache loss")
        for reference in references:
            ctx.equal(reference["binding_generation"], self.secondary["binding_generation"], "secondary backup generation")
            ctx.equal(reference["head"], self.secondary["head"], "secondary backup exact Git revision")
            ctx.equal(reference["objects"], [{key: self.secondary[key] for key in ("sha256", "size")}],
                      "server independently verifies secondary length and SHA-256 on restore")

    def profiled(self, command):
        raw = self.run([sys.executable, "-c", self.profiled_code, str(hs.ROOT / "scripts"), command],
                       label="profiled-lfs-" + command)
        result = json.loads(raw)
        if command == "configure":
            path = self.base / "node/config/native.json"
            document = native_config(json.loads(path.read_text()), self.base / "runtime",
                                     self.base / "node/repositories")
            path.write_text(json.dumps(document))
        return result

    def refresh_sources(self):
        # The Git sources stay frozen, including while the upstreams are
        # offline. The provider availability observation has its own 30 s
        # admission age limit and must still be refreshed across both workers.
        if not self.configured:
            return
        now = time.monotonic()
        if now - self.last_sync < stack.SYNC_EVERY_S:
            return
        try:
            self.profiled("observe")
        except hs.ScenarioError:
            # Retry on the next poll if the disposable server is restarting.
            return
        self.last_sync = now

    def block_upstream(self):
        super().block_upstream()
        upstream = self.secondary["upstream"]
        self.compose("exec", "-T", "aq-git", "sh", "-ec",
                     f'test -d {upstream}.offline || mv {upstream} {upstream}.offline', label="secondary-offline")

    def restore_upstream(self):
        super().restore_upstream()
        upstream = self.secondary["upstream"]
        self.compose("exec", "-T", "aq-git", "sh", "-ec",
                     f'test ! -d {upstream}.offline || mv {upstream}.offline {upstream}', label="secondary-online")

    def worker(self, name):
        worker = super().worker(name)
        # Enrollment copies the native template verbatim. Never let two
        # separately enrolled services share node_git's object store.
        node = self.nodes[name]
        path = node.config_dir / "native.json"
        document = json.loads(path.read_text())
        document["node_git"]["repositories"] = str(node.home / "repositories")
        # The worker advertises workspace expansion (needed for the read-only
        # secondary) only when its state maps onto the sandbox daemon. Run-native
        # workers share the host with the rootless daemon: an identity mapping.
        # Registration canonicalizes git_root before the first checkout. A copied
        # template can still point outside this worker's mapping or at a missing directory.
        state_dir = node.home / "template-state"
        state_dir.mkdir(mode=0o700, exist_ok=True)
        document["state_dir"] = str(state_dir)
        git_root = state_dir / "git"
        git_root.mkdir(mode=0o700, exist_ok=True)
        document["git_root"] = str(git_root)
        docker = document["executor"]["settings"]["host"]["docker_local"]
        docker["workspace_bind_paths"] = {"worker_root": str(node.home), "daemon_root": str(node.home)}
        path.write_text(json.dumps(document))
        worker["repositories"] = document["node_git"]["repositories"]
        return worker

    def wait_running(self, task, worker):
        def running():
            rows = self.rows("SELECT json_build_object('attempt_id', a.attempt_id, 'node', a.node_id, "
                             "'task', a.task_id, 'base', coalesce(g.lease,g.base)) "
                             "FROM execution_attempts a JOIN delivery_git_grants g USING(attempt_id) "
                             "JOIN profiled_phase_execution_grants p USING(attempt_id) "
                             "WHERE a.task_id=:'p0' AND a.node_id=:'p1' ORDER BY a.attempt_id",
                             task, worker["node_id"], label="lfs-running")
            if rows:
                return rows[-1]
            raise hs.ScenarioError(f"inventory: {json.dumps(self.inventory(worker))}; "
                                   f"admission: {json.dumps(self.admission(task))[:1500]}")
        return self.wait(f"the grant-backed native attempt on {worker['name']}", running, stack.RUNNING_S)

    def graceful_stop(self, worker, attempt):
        # X7's managed query requires a source_transfers row. A delivery grant
        # instead records the accepted task-ref head in delivery_pushed_results.
        self.machine_action(worker, "worker.stop")
        if self.crash_point != "none":
            self.interrupt_server(attempt)
        return self.await_handoff(worker, attempt)

    def await_handoff(self, worker, attempt):
        def recorded():
            rows = self.rows("SELECT json_build_object('reason', h.reason, 'node_id', h.node_id, "
                             "'checkpoint_oid', p.head, 'report_id', p.report_id) "
                             "FROM attempt_handoffs h JOIN profiled_result_heads r USING(attempt_id) "
                             "JOIN delivery_pushed_results p USING(attempt_id,report_id) "
                             "WHERE h.attempt_id=:'p0' AND p.head IS NOT NULL",
                             attempt["attempt_id"], label="lfs-handoff")
            return rows[0] if rows else None
        found = self.wait("the pushed result and owner-stop handoff", recorded, stack.HANDOFF_S)

        def settled():
            rows = self.rows("SELECT json_build_object('effects', h.state #>> '{effects,kind}', "
                             "'retention', h.state #>> '{retention,kind}', 'trigger', s.trigger, "
                             "'slot', s.evidence -> 'slot') FROM profiled_authority_hot h "
                             "LEFT JOIN stopped_attempt_settlements s USING(attempt_id) "
                             "WHERE h.attempt_id=:'p0'", attempt["attempt_id"], label="lfs-handoff-settlement")
            state = rows[0] if rows else {}
            if state.get("effects") == "quiescent" and state.get("retention") == "retained":
                return state
            raise hs.ScenarioError(f"predecessor settlement so far: {json.dumps(state)}")

        # A result row can commit before the worker finishes the slot, clears
        # finishing_attempt, and posts its next machine report. Keep the
        # service online so the server can settle the stopped attempt.
        found["settlement"] = self.wait("the predecessor's stopped-attempt settlement", settled, stack.HANDOFF_S)
        self.stop(worker)
        return found

    def quiesce(self, worker):
        node = self.nodes.get(worker["name"])
        if node and node.process and node.process.poll() is None:
            # P20 deliberately preserves active agents across a service stop.
            # End the attempt through owner control before removing its store.
            self.machine_action(worker, "worker.stop")
            sandbox = ["docker", "--host", "unix://" + self.socket]
            self.wait("the owner-stopped sandbox before service teardown",
                      lambda: not self.run([*sandbox, "ps", "-q"], label="lfs-quiesce", quiet=True).strip(),
                      stack.HANDOFF_S)
        self.stop(worker)

    def observation(self, phase):
        def found():
            seen = self.sandbox_observation()
            if seen and seen.get("phase") == phase:
                return seen
            raise hs.ScenarioError(f"fixture observation so far: {json.dumps(seen)}")
        return self.wait(phase, found, stack.RUNNING_S)

    def imports(self, attempt):
        return self.rows("SELECT json_build_object('operation_id', i.checkpoint_operation_id, "
                         "'import_operation_id', i.import_operation_id, 'repository_id', i.repository_id, "
                         "'binding_generation', i.binding_generation, 'base', i.base, 'head', i.head, "
                         "'state', i.state, 'receipt', i.receipt, 'missing', i.missing, "
                         "'custody_receipts', (SELECT count(*) FROM lfs_source_receipts r "
                         "WHERE r.candidate_receipt_id=i.import_operation_id)) "
                         "FROM lfs_checkpoint_imports i WHERE i.attempt_id=:'p0' ORDER BY i.created_at",
                         attempt["attempt_id"], label="lfs-imports")

    def repository_identity(self, attempt, worker):
        node = self.nodes[worker["name"]]
        _, grant = self.http(f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}", token=node.credential)
        return grant["repository_id"]

    def blob(self, source, revision, path):
        # Ask the same repository and generation as the corresponding LFS read.
        result = self.git_rpc(source["repository_id"], "blob", {
            "commit": {"algorithm": "sha1", "hex": revision}, "path": path, "max_bytes": 1024,
        }, generation=source["binding_generation"])
        content = base64.b64decode(result["content_base64"], validate=True)
        if len(content) != result["size"] or len(content) > 1024:
            raise hs.ScenarioError("Git LFS pointer response length differs")
        return content

    def retained_object(self, receipt, revision, expected):
        repository, generation = receipt["repository_id"], receipt["binding_generation"]
        commit = {"algorithm": "sha1", "hex": revision}
        identity = {"repository_id": repository, "binding_generation": generation, "commit": commit}
        inventory = self.git_rpc(repository, "lfs.inventory", {"commit": commit}, generation=generation)
        if any(inventory.get(key) != value for key, value in identity.items()):
            raise hs.ScenarioError("historical LFS inventory changed the exact source identity")
        inventory_sha = inventory["inventory_sha256"]
        request = {"protocol_version": 1, "request_id": str(uuid.uuid4()), "operation": "lfs.read",
                   "repository_id": repository, "expected_binding_generation": generation, "deadline_ms": 60000,
                   "params": {"commit": commit, "inventory_sha256": inventory_sha, **expected,
                              "source": {"kind": "retention", "retention_handle": receipt["retention_handle"]}}}
        # Same trusted raw stream as L9b's real-peer fixture. Keep object
        # bytes out of the log and bound the read before returning them.
        raw = self.compose("exec", "-T", "aq-git", "python3", "-c", '''import base64, socket, sys
with socket.socket(socket.AF_UNIX) as peer:
    peer.settimeout(60)
    peer.connect("/run/aq-git/central.sock")
    peer.sendall(sys.stdin.buffer.read())
    peer.shutdown(socket.SHUT_WR)
    with peer.makefile("rb") as reply:
        header = reply.readline(65537)
        if len(header) > 65536 or not header.endswith(b"\\n"):
            raise SystemExit("invalid Git LFS reply frame")
        sys.stdout.buffer.write(header)
        sys.stdout.buffer.write(base64.b64encode(reply.read(int(sys.argv[1]) + 1)))
''', str(expected["size"]), input=json.dumps(request) + "\n", secret=True, label="lfs-retained-read")
        header, encoded = raw.split("\n", 1)
        reply = json.loads(header)
        result = {**identity, "inventory_sha256": inventory_sha, "encoding": "raw", **expected}
        if reply.get("ok") is not True or reply.get("request_id") != request["request_id"] or reply.get("result") != result:
            raise hs.ScenarioError("Git refused the historical LFS read under its exact retention handle")
        return base64.b64decode(encoded, validate=True)

    def restore_versions(self, worker, attempt, revisions, receipt):
        """Clone under the successor grant and read exact historical versions under the import handle."""
        node = self.nodes[worker["name"]]
        _, grant = self.http(f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}", token=node.credential)
        if grant["repository_id"] != receipt["repository_id"] or attempt["base"] != receipt["source"]["hex"]:
            raise hs.ScenarioError("successor grant does not select the retained checkout")
        root = node.home / "offline-restore"
        if root.exists():
            raise hs.ScenarioError("restore directory is not cold")
        executable = self.base / "runtime/git-runtime/bin/git"
        env = {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0",
               "GIT_CONFIG_COUNT": "2", "GIT_CONFIG_KEY_0": "http.extraHeader",
               "GIT_CONFIG_VALUE_0": "Authorization: Bearer " + node.credential,
               "GIT_CONFIG_KEY_1": "http.extraHeader", "GIT_CONFIG_VALUE_1": "AQ-Attempt: " + attempt["attempt_id"]}
        self.run([str(executable), "clone", "--quiet", "--no-checkout", "--branch",
                  grant["task_ref"].removeprefix("refs/heads/"), self.worker_url + grant["endpoint"], str(root)],
                 env=env, label="lfs-cold-history")

        def raw(revision, path):
            # The command logger decodes text and normalizes line endings.
            return subprocess.check_output(
                [str(executable), "-C", str(root), "cat-file", "blob", f"{revision}:{path}"], timeout=60)
        asset.verify_blobs(raw, revisions)
        restored = []
        for label, data in zip(("revision-1", "revision-2"), asset.versions(), strict=True):
            revision = revisions[label]
            content = self.retained_object(receipt, revision, asset.facts(data))
            if content != data:
                raise hs.ScenarioError(f"cold authorized {label} read differs from the independent fixture bytes")
            path = node.home / "restored" / label / asset.PATH
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            restored.append({"revision": revision, "repository_id": receipt["repository_id"],
                             "binding_generation": receipt["binding_generation"], **asset.facts(path.read_bytes())})
        return restored


def unpublished_checkpoint(ctx, *, before_successor=None, after_successor=None, secondary_backup=True):
    b = ctx.backend
    repo = b.repository("plain")
    first, second = b.worker("worker-one"), b.worker("worker-two")
    ctx.check(first["node_id"] != second["node_id"], "distinct worker identities")
    ctx.check(b.store(first) != b.store(second), "isolated worker stores")
    ctx.check(first["repositories"] != second["repositories"], "isolated Git object stores")
    ctx.equal(hs.directory_bytes(second["repositories"]), 0, "second worker starts without cached objects")
    task = b.task(repo, title="Unpublished LFS history custody")
    # Stop active agents while their grants remain current; retiring first
    # could revoke the authority needed to retain a stopped result.
    ctx.defer("retire fixture task", lambda: b.retire_task(task))
    ctx.defer("stop worker-one", lambda: b.quiesce(first))
    ctx.defer("stop worker-two", lambda: b.quiesce(second))
    b.start(first)
    attempt = b.wait_running(task, first)
    ctx.equal(attempt["base"], repo.commits["base"], "plain frozen base")
    ctx.equal(b.grant(attempt, first)["status"], 200, "actual writable Git grant")
    repository = b.repository_identity(attempt, first)
    seen = b.observation("lfs-first")
    ctx.equal(seen["objects"], [asset.facts(data) for data in asset.versions()], "independent object identities")
    ctx.equal(seen["materialized"], asset.facts(asset.versions()[0]), "tip reverted to revision one")
    ctx.event("unpublished_history", revisions=seen["revisions"], objects=seen["objects"],
              head_asset=seen["materialized"])
    b.arm()
    handoff = b.graceful_stop(first, attempt)
    ctx.equal(handoff.get("reason"), smoke.HANDOFF_REASON, "graceful predecessor handoff")
    ctx.event("predecessor_settled_before_service_stop", attempt=attempt["attempt_id"], **handoff["settlement"])
    rows = b.imports(attempt)
    ctx.check(bool(rows), "worker used the workspaces LFS exchange")
    for row in rows:
        ctx.equal(row["state"], "accepted", "range accepted")
        ctx.equal(row["custody_receipts"], 1, "one custody receipt per import")
        ctx.equal(row["binding_generation"], 1, "binding generation retained beside repository and revision")
        ctx.equal(row["repository_id"], repository, "import belongs to the granted repository")
        ctx.equal(row["base"], repo.commits["base"], "import starts at the plain frozen base")
        ctx.equal(row["head"], handoff["checkpoint_oid"], "import ends at the accepted result")
        receipt = row["receipt"]
        ctx.equal(receipt["operation_id"], row["import_operation_id"], "exact import receipt operation")
        ctx.equal(receipt["repository_id"], repository, "receipt repository identity")
        ctx.equal(receipt["binding_generation"], 1, "receipt binding generation")
        ctx.equal(receipt["base"]["hex"], row["base"], "receipt base revision")
        ctx.equal(receipt["source"]["hex"], row["head"], "receipt accepted revision")
    # Exact coverage comes from the actual peer receipt, not a simulated ack.
    retained = next((row["receipt"] for row in rows if row["receipt"].get("lfs", {}).get("objects") == 2), None)
    ctx.check(retained is not None,
              "accepted range includes both distinct objects after the revert")
    ctx.check(any(asset.facts(asset.versions()[1]) in row["missing"] for row in rows),
              "actual missing-object negotiation includes the reverted intermediate asset")
    ctx.equal(asset.verify_blobs(lambda revision, path: b.blob(retained, revision, path), seen["revisions"]),
              seen["objects"], "raw pointer blobs")
    ctx.measure("imports", rows)
    pushes = b.http(b.peer_control)[1]["events"]
    accepted = [event for event in pushes if event["event"] == "task_ref_push" and event["accepted"]]
    ctx.equal(len(accepted), 1, "one accepted task-ref transition")
    ctx.equal(accepted[0]["reference"], f"refs/heads/aq/{task}", "accepted transition names this task ref")
    ctx.equal(accepted[0]["new"], handoff["checkpoint_oid"], "accepted ref names the retained result")
    ctx.measure("accepted_ref_transitions", accepted)
    if b.crash_point != "none":
        loss = b.crash_evidence
        ctx.event("process_loss_replayed", **loss)
        ctx.check(bool(loss["before"]), "staged operation exists before process loss")
        before = loss["before"][-1]
        ctx.equal(before["custody_receipts"], 1 if b.crash_point == "receipt-recorded" else 0,
                  "absence or durable SQL receipt at the coordinated boundary")
        ctx.check(any(row["import_operation_id"] == before["import_operation_id"] for row in rows),
                  "replay uses the same import operation")
    ctx.equal(b.upstream("rev-parse", "refs/heads/main", label="upstream-tip").strip(),
              repo.commits["base"], "no LFS history published upstream")
    b.block_upstream()
    ctx.defer("restore upstream", b.restore_upstream)
    ctx.event("upstream_and_worker_one_offline")
    if before_successor:
        before_successor(ctx, task, first, second, retained, seen)
    b.start(second)
    successor = b.wait_running(task, second)
    cold = b.observation("lfs-successor")
    ctx.equal(cold["materialized"], asset.facts(asset.versions()[0]), "cold successor materialized the head")
    ctx.equal(successor["base"], handoff["checkpoint_oid"], "successor starts from retained task ref")
    ctx.event("cold_head_materialized", attempt=successor["attempt_id"], asset_identity=cold["materialized"])
    secondary = b.secondary_access(second, successor, rows[0])
    ctx.equal(secondary["primary_grant"], 200, "secondary refusal is checked under an active primary grant")
    ctx.equal(secondary["secondary_checkpoint"], 403, "read-only source cannot submit a parent checkpoint range")
    ctx.equal(secondary["read"], 200, "separate authorized read-only source remains readable offline")
    ctx.check(secondary["pointer_matches"], "secondary raw Git pointer matches independent bytes")
    ctx.equal(secondary["materialized"], asset.facts(asset.secondary_bytes()), "independent secondary bytes")
    ctx.event("secondary_authority_checked", primary_grant=secondary["primary_grant"],
              secondary_checkpoint=secondary["secondary_checkpoint"], read=secondary["read"],
              pointer_matches=secondary["pointer_matches"], object_identity=secondary["materialized"])
    restored = b.restore_versions(second, successor, seen["revisions"], retained)
    ctx.equal([{key: row[key] for key in ("sha256", "size")} for row in restored], seen["objects"],
              "both retained versions restored in worker two's cold store under the import handle")
    ctx.event("cold_versions_restored", versions=restored)
    if after_successor:
        after_successor(ctx, task, first, second, retained, seen)
    if secondary_backup:
        b.backup_secondary(ctx, task, first, second)
    ctx.measure("limits", ["Historical restore clones under worker two's grant and reads through the trusted Git retention handle",
                           "Interrupted upload and authority corruption reuse protected real-peer selectors"])


CASES = [hs.Case("unpublished-lfs-checkpoint", unpublished_checkpoint,
                 fixtures=(*smoke.IMAGE_FIXTURE_NAMES, "git", "plain-parent"))]


def main(argv=None):
    argv = sys.argv if argv is None else argv
    # smoke.main owns selection, preflight, assertions, evidence and all teardown.
    # Kept outside smoke.main's selection: each CI matrix entry has one stack,
    # one stable operation and one boundary; none silently skips another case.
    import argparse
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--crash-point", choices=("none", "pre-acceptance", "git-accepted", "receipt-recorded"), default="none")
    parser.add_argument("--evidence-dir", type=Path, default=os.environ.get("AQ_HANDOFF_EVIDENCE_DIR"))
    options, rest = parser.parse_known_args(argv[1:])
    evidence = options.evidence_dir or Path(tempfile.mkdtemp(prefix="aq-lfs-custody-evidence-"))
    return smoke.main([argv[0], *rest, "--evidence-dir", str(evidence)],
                      backend=ImageBackend(crash_point=options.crash_point, evidence_dir=evidence), cases=CASES,
                      evidence_argv=argv,
                      fixtures={**smoke.common_fixtures(), **smoke.image_fixtures(os.environ)})


if __name__ == "__main__":
    sys.exit(main())
