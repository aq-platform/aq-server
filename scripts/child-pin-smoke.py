#!/usr/bin/env python3
"""Packaged two-worker proof of direct registered children (Git submodules M10b).

Runs on the LFS custody sibling's disposable stack (scripts/lfs-custody-smoke.py,
itself X7's stack from scripts/handoff_stack.py): PostgreSQL, Graph, central
aq-git, the server image and two separately enrolled run-native worker services
whose sandboxes run on the dedicated rootless Docker daemon. Everything goes
through supported interfaces: Compose, central aq-git requests, the owner
project, submodule-mapping and Settings APIs, Graph mutations, the node's worker
grant routes, the sandbox daemon's inspect/exec, and read-only SQL for evidence.

Six child projects are registered as distinct repositories (child 0 is the mixed
child with a Git LFS asset; see scripts/child_pin_fixture.py). Each child's main
advances to B after the pinned A (and, for the mixed child, C) commits, its
upstream is removed before any parent assignment is prepared, and only central
custody can supply the pins. Cases (all required):

  pins-1-handoff     one mixed child at A: build on worker one against the
                     read-only mount, owner-stop handoff, server restart, cold
                     successor on worker two from central custody only
  mixed-retained-c   the parent moves the mixed child's pin to C: C's bytes
                     under the child's own read grant, no substitution of A,
                     missing C repaired in place, revoked share fenced until
                     a fresh assignment receives the restored revision
  pins-6-concurrent  six distinct children at A: two attempts build at once on
                     two workers from independent per-attempt snapshots;
                     unchanged pins, parent-only results
  child-refusals     an unmapped child, a revoked share and a tampered gitlink
                     are refused before any attempt starts; repairing each
                     gives exactly one pickup

The archive copy-back shapes (mounted entries present and absent) are the
pinned worker's `without_children` behavior, exercised by its submodule_docker
tests and by scripts/test-child-pin-replay.py; this driver checks the copied
back parent result in central Git. Docker Desktop is not exercised here: the
portable replay (scripts/child_pin_replay.py) is the Docker Desktop path.
"""
import argparse
import base64
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
import child_pin_fixture as fx  # noqa: E402
import handoff_scenarios as hs  # noqa: E402
import handoff_stack as stack  # noqa: E402

smoke = stack.load("handoff_smoke", "handoff-smoke.py")
lfs = stack.load("lfs_custody_smoke", "lfs-custody-smoke.py")

CHILDREN = 6
# Qualify the generated runtime for both independent source features before the
# definitions are hashed. The pinned worker still proves each one itself.
PROFILED_FEATURES = ("import json,sys; sys.path.insert(0,sys.argv[1]); import profiled; "
                     "profiled.CAPABILITIES.extend([{'id':'lfs_v1','version':1},{'id':'submodule_v1','version':1}]); "
                     "print(json.dumps(getattr(profiled,sys.argv[2])()))")
SUBMODULE_REFUSAL = "submodule_source"
# A refused worker read: authorization or a missing/withheld source.
REFUSED_READ = (403, 404, 409, 410, 422, 503)
# Run in aq-git with $1 a commit: the full tree of the repository holding it.
RESULT_TREE = """for objects in $(find /var/lib/aq -type d -name objects -prune); do
  dir=${objects%/objects}
  git --git-dir "$dir" cat-file -e "$1^{commit}" 2>/dev/null || continue
  git --git-dir "$dir" ls-tree -r --full-tree "$1"
  exit 0
done
echo "no repository holds $1" >&2
exit 3"""
# The same, for one file of that commit ($2).
RESULT_FILE = RESULT_TREE.replace('ls-tree -r --full-tree "$1"', 'show "$1:$2"')


class FixtureFailed(Exception):
    """The sandbox agent reported a failed build: waiting longer cannot help."""


def remote(index):
    return f"/var/lib/aq/remotes/child-{index}.git"


def child_script(index):
    """Shell run in aq-git: the child upstream with its ordered commits; prints `label oid` lines."""
    upstream = remote(index)
    lines = ["set -eu", f"R={upstream}", 'W="$R.work"', 'rm -rf "$R" "$W"', 'mkdir -p "${R%/*}"',
             'git init -q --bare --initial-branch=main "$R"', 'git init -q --initial-branch=main "$W"', 'cd "$W"']
    for label, files in fx.revisions(index):
        lines.append("git rm -q -r --ignore-unmatch -- . >/dev/null")
        for name, text in sorted(files.items()):
            lines += [f"mkdir -p \"$(dirname {stack.shell_quote(name)})\"",
                      f"printf '%s' {stack.shell_quote(text)} > {stack.shell_quote(name)}"]
        lines += ["git add -A", f"git {stack.GIT_IDENTITY} commit -q -m {stack.shell_quote('Child ' + label)}",
                  f'echo "{label} $(git rev-parse HEAD)"']
    lines += ['git push -q "$R" HEAD:refs/heads/main', "cd /", 'rm -rf "$W"']
    return "\n".join(lines) + "\n"


def parent_script(files, gitlinks, message):
    """Shell run in aq-git: replace the parent upstream main with `files` plus mode 160000 `gitlinks`."""
    script = stack.base_script(files, message)
    links = "".join(f"git update-index --add --cacheinfo 160000,{oid},{stack.shell_quote(path)}\n"
                    for path, oid in sorted(gitlinks.items()))
    marker = "git add -A\n"
    if script.count(marker) != 1:
        raise hs.ScenarioError("the upstream base script changed shape")
    return script.replace(marker, marker + links)


def replace_policies(text, policies):
    """The generated [profiled_execution] with `policies` (by project) replaced or added,
    and its revision bumped so the server installs them."""
    profiled = stack.load("child_profiled", "profiled.py")
    config = tomllib.loads(text)["profiled_execution"]
    previous = "projects = " + profiled.toml_value(config["projects"])
    old = f"[profiled_execution]\nrevision = {config['revision']}\n"
    if text.count(previous) != 1 or text.count(old) != 1:
        raise hs.ScenarioError("generated profiled projects changed shape")
    merged = {p["project_id"]: p for p in config["projects"]}
    merged.update({p["project_id"]: p for p in policies})
    return text.replace(previous, "projects = " + profiled.toml_value(list(merged.values()))).replace(
        old, f"[profiled_execution]\nrevision = {config['revision'] + 1}\n")


def immutable(project, oid, handle):
    return {"project_id": project, "enabled": True, "priority": 0,
            "source": {"kind": "immutable", "object": {"format": "sha1", "hex": oid}}, "retention_handle": handle}


class ImageBackend(lfs.ImageBackend):
    """The LFS custody stack without its secondary source, with six registered children."""

    def __init__(self, **kwargs):
        super().__init__(crash_point="none", **kwargs)
        self.children = []
        self.parent_key = None
        self.current_parent = None
        # Machines an owner stop left stopped; the next start lets them take work again.
        self.stopped = set()

    def delivery_config(self):
        return super().delivery_config().replace("lfs-boundary.sock", "git-http.sock")

    def start_stack(self):
        # These cases never inject a lost reply. Use the real worker and Git
        # endpoints directly, without the two LFS interruption proxies.
        stack.ImageBackend.start_stack(self)

    def graceful_stop(self, worker, attempt):
        found = super().graceful_stop(worker, attempt)
        self.stopped.add(worker["name"])
        return found

    def quiesce(self, worker):
        node = self.nodes.get(worker["name"])
        if node and node.process and node.process.poll() is None:
            self.stopped.add(worker["name"])
        super().quiesce(worker)

    def start(self, worker):
        if worker["name"] in self.stopped:
            self.machine_action(worker, "worker.start")
            self.stopped.discard(worker["name"])
        super().start(worker)

    def identities(self):
        found = super().identities()
        found.update(scenario="child-pin/v1", children=self.children, parent=self.current_parent,
                     scenario_sources={name: stack.sha_file(hs.ROOT / "scripts" / name) for name in
                                       ("child-pin-smoke.py", "child_pin_fixture.py", "handoff-fixture-agent.py",
                                        "lfs-custody-smoke.py", "handoff_stack.py")})
        return found

    # Setup -----------------------------------------------------------

    def seed(self):
        # X7's seed without the LFS sibling's selector base: the children's
        # upstreams first, then a parent that already pins their A commits.
        stack.ImageBackend.seed(self)
        for index in range(CHILDREN):
            out = self.compose("exec", "-T", "aq-git", "sh", "-s", input=child_script(index),
                               label=f"child-{index}-upstream")
            pins = dict(line.split() for line in out.strip().splitlines() if line.strip())
            if set(pins) != {label for label, _ in fx.revisions(index)}:
                raise hs.ScenarioError(f"child {index} upstream was not created")
            self.children.append({"index": index, "path": fx.child_path(index), "pins": pins,
                                  "main": pins["B"], "project_id": str(uuid.uuid4()),
                                  "repository_id": str(uuid.uuid4()), "binding_generation": 1,
                                  "upstream": remote(index)})
        self.seed_base = self.write_parent(1, {0: "A"}, "handoff")["commit"]

    def configure_execution(self):
        # X7's configuration with node_git (the LFS sibling's profiled()), but no secondary source.
        stack.ImageBackend.configure_execution(self)
        for child in self.children:
            self.register_child(child)
        self.set_policies([immutable(c["project_id"], c["main"], c["retention_handle"]) for c in self.children])
        self.current_parent = self.write_parent(1, {0: "A"}, "handoff", commit=self.seed_base)
        self.parent_key = (1, (("0", "A"),), "handoff", None)
        self.map_children()
        # The disposable server defaults to two slots per enrolled node.
        # Assign one before enrollment so neither node can take both builds.
        url = self.server + "/api/worker-management"
        _, settings = self.http(url)
        self.http(url + "/default/node-slots", {
            "operation_id": str(uuid.uuid4()), "expected_revision": settings["node_slot_default"]["revision"],
            "max_agents": 1})

    def profiled(self, command):
        raw = self.run([sys.executable, "-c", PROFILED_FEATURES, str(hs.ROOT / "scripts"), command],
                       label="profiled-child-" + command)
        result = json.loads(raw)
        if command == "configure":
            path = self.base / "node/config/native.json"
            path.write_text(json.dumps(lfs.native_config(json.loads(path.read_text()), self.base / "runtime",
                                                         self.base / "node/repositories")))
        return result

    def register_child(self, child):
        repository, index = child["repository_id"], child["index"]
        self.git_rpc(repository, "repo.register", {"binding": {
            "identity": f"child-pin-{index}-{repository}", "mode": "central", "remote_url": child["upstream"],
            "allow_file_transport": True, "allowed_refs": ["refs/heads/main"], "allowed_targets": ["refs/heads/main"],
            "feature_profile": "lfs_v1" if fx.lfs_objects(index) else "no_attributes_v1"}}, mutate=True)
        synced = self.git_rpc(repository, "repo.sync", {"refs": ["refs/heads/main"]}, mutate=True)
        if (synced.get("refs") or {}).get("refs/heads/main") != child["main"]:
            raise hs.ScenarioError(f"child {index} central main is not B")
        objects = fx.lfs_objects(index)
        child["handles"] = {}
        # Retained revisions first, so their tracked bytes enter central custody
        # through aq-git's own checkpoint verification (the L9a fixture path).
        for label in [*objects, "B"]:
            data = objects.get(label) or (objects.get("A") if objects else None)
            child["handles"][label] = self.checkpoint_revision(repository, child["pins"][label], data)
        child["retention_handle"] = child["handles"]["B"]
        child["objects"] = {label: fx.facts(data) for label, data in objects.items()}
        _, parent = self.http(self.server + "/api/projects/" + self.dev.PROJECT)
        binding = json.loads(json.dumps(parent["binding"]))
        binding.update(project_id=child["project_id"], repository_id=repository, name=f"Child pin fixture {index}")
        # Child projects supply checkouts only. Sharing the parent Graph
        # workspace makes each child poll for the parent's build tasks.
        workspace = str(uuid.uuid4())
        self.http(f"{self.graph}/v1/workspaces/{workspace}/provision", method="POST", token=self.graph_token())
        binding["graph_workspace_id"] = workspace
        binding.pop("publication", None)
        binding["ceilings"]["permissions"].append(self.share())
        self.http(self.server + "/api/projects/" + child["project_id"], {
            "operation_id": str(uuid.uuid4()), "expected_revision": 0, "binding": binding})

    def share(self):
        return {"operation": "workspace.share.read", "scope_reference": "project:" + self.dev.PROJECT}

    def checkpoint_revision(self, repository, oid, data):
        """Retain `oid` centrally through a quiescent head checkpoint; returns its handle."""
        base = {"algorithm": "sha1", "hex": oid}
        workspace = self.git_rpc(repository, "workspace.create", {"base": base}, mutate=True)
        if data is not None:
            sha = fx.sha256(data)
            cached = str(Path(workspace["path"]) / ".git/lfs/objects" / sha[:2] / sha[2:4] / sha)
            self.compose("exec", "-T", "aq-git", "python3", "-c",
                         "import base64,pathlib,sys; p=pathlib.Path(sys.argv[1]); "
                         "p.parent.mkdir(parents=True,exist_ok=True); p.write_bytes(base64.b64decode(sys.stdin.buffer.read()))",
                         cached, input=base64.b64encode(data).decode(), label="child-lfs-cache")
        saved = self.git_rpc(repository, "workspace.checkpoint", {
            "workspace_id": workspace["workspace_id"], "expected_generation": 1, "expected_head": base,
            "quiescent": True, "mode": "head"}, mutate=True)
        if saved["source"] != base:
            raise hs.ScenarioError("a child checkpoint changed the selected revision")
        self.git_rpc(repository, "workspace.retire", {
            "workspace_id": workspace["workspace_id"], "expected_generation": saved["workspace_generation"],
            "expected_head": base, "quiescent": True}, mutate=True)
        return saved["retention_handle"]

    def set_policies(self, policies):
        path = self.base / "intelligence.toml"
        path.write_text(replace_policies(path.read_text(), policies))
        self.restart_server("server-with-child-policies")

    def restart_server(self, label="server-restart"):
        """A fresh server process over the same database and Git service."""
        self.prepared = self.dev.prepare()
        self.compose("up", "-d", "--no-build", "--force-recreate", "--wait", "--wait-timeout", "300", "server",
                     label=label)
        self.last_sync = 0.0

    # Parent sources ----------------------------------------------------

    def write_parent(self, count, labels, mode, tamper=None, commit=None):
        gitlinks = {fx.child_path(i): self.children[i]["pins"][labels.get(i, "A")] for i in range(count)}
        if tamper is not None:
            # A gitlink that names a commit no child custody holds.
            gitlinks[fx.child_path(tamper)] = fx.sha256(b"tampered pin")[:40]
        files = fx.parent_files(count, labels, mode)
        if commit is None:
            out = self.compose("exec", "-T", "aq-git", "sh", "-s", label="parent-upstream",
                               input=parent_script(files, gitlinks, f"Parent pins {count} children ({mode})"))
            commit = out.strip().splitlines()[-1]
        blob = self.upstream("rev-parse", f"{commit}:.gitmodules", label="parent-modules").strip()
        if blob != fx.blob_oid(files[".gitmodules"].encode()):
            raise hs.ScenarioError("the parent .gitmodules blob differs from the fixture bytes")
        return {"commit": commit, "modules_blob": blob, "count": count, "labels": dict(labels), "mode": mode,
                "gitlinks": gitlinks, "tamper": tamper}

    def parent(self, count, labels, mode, tamper=None):
        """Make the parent project's source exactly this parent commit (one server restart)."""
        key = (count, tuple(sorted((str(k), v) for k, v in labels.items())), mode, tamper)
        if key == self.parent_key:
            return self.current_parent
        parent = self.write_parent(count, labels, mode, tamper)
        synced = self.git_rpc(self.dev.REPOSITORY, "repo.sync", {"refs": ["refs/heads/main"]}, mutate=True)
        if (synced.get("refs") or {}).get("refs/heads/main") != parent["commit"]:
            raise hs.ScenarioError("central parent main is not the new parent commit")
        handle = self.checkpoint_revision(self.dev.REPOSITORY, parent["commit"], None)
        self.set_policies([immutable(self.dev.PROJECT, parent["commit"], handle)])
        self.parent_key, self.current_parent = key, parent
        return parent

    # Owner mapping and shares ------------------------------------------

    def check(self, parent):
        return self.http(f"{self.server}/api/projects/{self.dev.PROJECT}/submodules/check",
                         {"commit": parent["commit"]})[1]

    def map_children(self):
        """Map each child path, taking the declaration digest the owner check reports for child 0."""
        reported = {c["path"]: c for c in self.check(self.current_parent).get("children", [])}
        found = reported.get(fx.child_path(0), {}).get("declaration_sha256")
        if found != fx.declaration_identity(0):
            raise hs.ScenarioError(f"the owner check reports declaration {found!r}, not the fixture's identity")
        for child in self.children:
            self.remap(child["index"])

    def mappings(self):
        return self.http(f"{self.server}/api/projects/{self.dev.PROJECT}/submodules")[1]["mappings"]

    def remap(self, index):
        child = self.children[index]
        return self.http(f"{self.server}/api/projects/{self.dev.PROJECT}/submodules", {
            "path": child["path"], "declaration_sha256": fx.declaration_identity(index),
            "child_project_id": child["project_id"], "repository_id": child["repository_id"],
            "binding_generation": child["binding_generation"]})[1]

    def unmap(self, index):
        found = [m for m in self.mappings() if m["path"] == fx.child_path(index)]
        if len(found) != 1:
            raise hs.ScenarioError(f"expected one mapping at {fx.child_path(index)}")
        self.http(f"{self.server}/api/projects/{self.dev.PROJECT}/submodules/{found[0]['mapping_id']}",
                  method="DELETE")

    def set_share(self, index, enabled):
        project = self.children[index]["project_id"]
        _, current = self.http(self.server + "/api/projects/" + project)
        binding = json.loads(json.dumps(current["binding"]))
        permissions = [p for p in binding["ceilings"]["permissions"] if p != self.share()]
        binding["ceilings"]["permissions"] = permissions + ([self.share()] if enabled else [])
        self.http(self.server + "/api/projects/" + project, {
            "operation_id": str(uuid.uuid4()), "expected_revision": current["revision"], "binding": binding})

    # Tasks, refusals and attempts ----------------------------------------

    def task(self, repo, title, blocked_by=None):
        task = stack.ImageBackend.task(self, repo, title, blocked_by)
        _, node = self.http(self.graph_url("/nodes/" + task), token=self.graph_token())
        node = node.get("node", node)
        self.mutate("child-project-" + task, "scope the child pin fixture task", [{
            "op": "update_node", "id": task, "expected_version": node["version"],
            "patch": {"metadata": {**node.get("metadata", {}), "aq:project_id": self.dev.PROJECT}}}])
        return task

    def wait_refusal(self, task, cause):
        def refused():
            rows = self.rows("SELECT refusal FROM task_offer_refusals WHERE task_id = :'p0'", task,
                             label="child-refusal")
            match = next((r for r in rows if r.get("code") == SUBMODULE_REFUSAL and r.get("cause") == cause), None)
            if match:
                return match
            raise hs.ScenarioError(f"refusals so far: {json.dumps(rows)[:1500]}")
        return self.wait(f"the {cause} refusal of task {task}", refused, stack.RUNNING_S)

    def refusal_details(self, task):
        """The task's recorded offer refusals, detail first: the annotation keeps only the case error."""
        rows = self.rows("SELECT refusal FROM task_offer_refusals WHERE task_id = :'p0'", task, label="child-refusal")
        return [{key: row.get(key) for key in ("code", "cause", "path", "detail", "action", "source", "service")
                 if row.get(key) is not None} for row in rows]

    def feature_lines(self):
        """Each node's source-feature evidence lines (aq-worker git_features::record)."""
        found = {}
        for name in self.nodes:
            log = self.logs / f"node-{name}.log"
            if log.exists():
                text = re.sub(r"\x1b\[[0-9;]*m", "", log.read_text(errors="replace"))
                found[name] = sorted({line.split(": ", 1)[-1][:300] for line in text.splitlines()
                                      if "workspace source feature" in line})[:6]
        return found

    def advertised(self, worker):
        """Capability ids anywhere in the node's committed inventory snapshot (evidence only)."""
        found = set()

        def walk(value):
            if isinstance(value, dict):
                for key, item in value.items():
                    if key == "capabilities" and isinstance(item, list):
                        found.update(c.get("id") for c in item if isinstance(c, dict) and c.get("id"))
                    walk(item)
            elif isinstance(value, list):
                for item in value:
                    walk(item)
        walk(self.rows("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id = :'p0'", worker["node_id"],
                       label="child-node-snapshot"))
        return sorted(found)

    def explained(self, task, action):
        """Run `action`; a timeout names the task's refusal details and the nodes' feature evidence."""
        try:
            return action()
        except hs.ScenarioError as error:
            raise hs.ScenarioError(f"refusals: {json.dumps(self.refusal_details(task))[:2500]}; "
                                   f"source features: {json.dumps(self.feature_lines())[:1200]}; {str(error)[:1500]}") from error

    def wait_running(self, task, worker):
        return self.explained(task, lambda: super(ImageBackend, self).wait_running(task, worker))

    def refresh_sources(self):
        # The launch proposal must reference the observation at offer time.
        # Hydrating six repositories can cross the normal refresh interval.
        if self.configured and time.monotonic() - self.last_sync >= stack.SYNC_EVERY_S:
            if self.query("SELECT EXISTS (SELECT 1 FROM execution_attempts a WHERE a.holds_task "
                          "AND NOT EXISTS (SELECT 1 FROM profiled_phase_execution_grants g "
                          "WHERE g.attempt_id = a.attempt_id))", label="child-preparing") == "t":
                return
        super().refresh_sources()

    def wait_running_any(self, task):
        return self.explained(task, lambda: self.running_any(task))

    def running_any(self, task):
        def running():
            rows = self.rows("SELECT json_build_object('attempt_id', a.attempt_id, 'node', a.node_id, "
                             "'task', a.task_id, 'base', coalesce(g.lease,g.base)) "
                             "FROM execution_attempts a JOIN delivery_git_grants g USING(attempt_id) "
                             "JOIN profiled_phase_execution_grants p USING(attempt_id) "
                             "WHERE a.task_id=:'p0' ORDER BY a.attempt_id", task, label="child-running")
            if rows:
                return rows[-1]
            raise hs.ScenarioError(f"admission: {json.dumps(self.admission(task))[:1500]}")
        return self.wait(f"task {task} running on any worker", running, stack.RUNNING_S)

    def started_attempts(self, task):
        """Every attempt that received an execution grant, in order."""
        return [r["attempt_id"] for r in self.rows(
            "SELECT json_build_object('attempt_id', a.attempt_id) FROM execution_attempts a "
            "WHERE a.task_id=:'p0' AND EXISTS(SELECT 1 FROM profiled_phase_execution_grants g "
            "WHERE g.attempt_id=a.attempt_id) ORDER BY a.attempt_id", task, label="child-attempts")]

    def wait_finished(self, attempt):
        def done():
            rows = self.rows("SELECT to_json(p.head) FROM profiled_result_heads r "
                             "JOIN delivery_pushed_results p USING(attempt_id, report_id) "
                             "WHERE r.attempt_id=:'p0' AND p.head IS NOT NULL", attempt["attempt_id"],
                             label="child-result")
            return rows[0] if rows else None
        return self.wait(f"the pushed result of attempt {attempt['attempt_id']}", done, stack.SETTLE_S)

    def node_record(self, node_id):
        return next(n.record for n in self.nodes.values() if n.record["node_id"] == node_id)

    # Sandbox evidence ----------------------------------------------------

    def sandbox(self, *args, label, check=True):
        return self.run(["docker", "--host", "unix://" + self.socket, *args], label=label, check=check, quiet=True)

    def containers(self, worker):
        return self.sandbox("ps", "-q", "--filter", "label=aq.node=" + worker["node_id"], label="child-sandboxes").split()

    def observation(self, worker, phase):
        def found():
            seen = []
            for container in self.containers(worker):
                out = self.sandbox("exec", container, "cat", stack.OBSERVATION, label="child-observation", check=False)
                if out.strip().startswith("{"):
                    seen.append(json.loads(out))
            match = next((s for s in seen if s.get("phase") == phase), None)
            if match and match.get("error"):
                raise FixtureFailed(f"the fixture failed its {phase} build: {match['error']}")
            if match:
                return match
            raise hs.ScenarioError(f"observations on {worker['name']} so far: {json.dumps(seen)[:1200]}")
        return self.wait(f"the {phase} build on {worker['name']}", found, stack.RUNNING_S)

    def mounts(self, worker):
        found = []
        for container in self.containers(worker):
            out = self.sandbox("inspect", "--format", "{{json .Mounts}}", container, label="child-mounts")
            found.append({"container": container, "mounts": json.loads(out or "[]")})
        return found

    def container_memory(self, worker):
        found = {}
        for container in self.containers(worker):
            out = self.sandbox("stats", "--no-stream", "--format", "{{json .}}", container, label="child-stats",
                               check=False)
            if out.strip().startswith("{"):
                stats = json.loads(out)
                found[container] = {key: stats.get(key) for key in ("MemUsage", "MemPerc", "PIDs")}
        return found

    def docker_runtime(self):
        server = json.loads(self.sandbox("version", "--format", "{{json .Server}}", label="child-docker-version") or "{}")
        client = self.run(["docker", "version", "--format", "{{.Client.Version}}"], label="child-docker-client",
                          check=False).strip()
        return {"kind": "linux rootless sandbox daemon (scripts/ci-sandbox-socket)", "client": client,
                "server": {key: (server or {}).get(key) for key in ("Version", "ApiVersion", "Os", "Arch",
                                                                     "KernelVersion")},
                "image": self.ids.get("sandbox_template")}

    # Git evidence ----------------------------------------------------------

    def result_tree(self, commit):
        out = self.compose("exec", "-T", "aq-git", "sh", "-c", RESULT_TREE, "tree", commit, label="child-result-tree")
        return [line for line in out.splitlines() if line.strip()]

    def result_file(self, commit, path):
        out = self.compose("exec", "-T", "aq-git", "sh", "-c", RESULT_FILE, "file", commit, path,
                           label="child-result-file")
        return json.loads(out)

    def staged_pins(self, task):
        return self.rows("SELECT json_build_object('project_id', s.target_project_id, 'gitlink', m.gitlink_oid, "
                         "'parent_commit', m.parent_commit, 'repository_id', s.repository_id, "
                         "'binding_generation', s.binding_generation, 'commit', s.commit_oid, 'access', s.access) "
                         "FROM task_workspace_submodule_sources m JOIN task_workspace_sources s "
                         "USING (home_project_id, task_id, target_project_id) WHERE m.task_id=:'p0' "
                         "ORDER BY s.target_project_id", task, label="child-staged-pins")

    def workspaces(self, worker, attempt):
        status, body = self.http(f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}/workspaces",
                                 token=self.nodes[worker["name"]].credential, expected=None)
        return status, body if isinstance(body, dict) else {}

    def child_read(self, worker, attempt, index, label):
        """The mixed child's tracked object at `label`, read under the child's own grant."""
        child = self.children[index]
        expected = child["objects"][label]
        url = (f"/v1/git/grants/{attempt['attempt_id']}/workspaces/lfs/{child['repository_id']}/"
               f"{expected['sha256']}/object?binding_generation={child['binding_generation']}"
               f"&checkout_head={child['pins'][label]}&size={expected['size']}")
        node = self.nodes[worker["name"]]
        request = urllib.request.Request(self.worker_url + url, headers={
            "Authorization": "Bearer " + node.credential, "AQ-Attempt": attempt["attempt_id"]})
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                return response.status, fx.facts(response.read(expected["size"] + 4096))
        except urllib.error.HTTPError as error:
            return error.code, None

    def wait_read(self, worker, attempt, index, label, want_ok):
        def reached():
            status, found = self.child_read(worker, attempt, index, label)
            if (status == 200) == want_ok:
                return {"status": status, "facts": found}
            raise hs.ScenarioError(f"read answered {status}")
        state = "readable" if want_ok else "refused"
        return self.wait(f"child {index} {label} object {state}", reached, stack.HANDOFF_S)

    def object_path(self, index, label):
        child = self.children[index]
        sha = child["objects"][label]["sha256"]
        out = self.compose("exec", "-T", "aq-git", "sh", "-c",
                           f"find /var/lib/aq -type f -name {sha} -path '*{child['repository_id']}*' -path '*lfs*'",
                           label="child-object-path", check=False)
        paths = [line for line in out.splitlines() if line.strip()]
        if len(paths) != 1:
            raise hs.ScenarioError(f"expected one central object for child {index} {label}, found {len(paths)}")
        return paths[0]

    def hide_object(self, index, label):
        path = self.object_path(index, label)
        self.compose("exec", "-T", "aq-git", "mv", "--", path, path + ".missing", label="child-object-missing")
        return path

    def restore_object(self, path):
        self.compose("exec", "-T", "aq-git", "sh", "-ec", f'test ! -e {stack.shell_quote(path)}.missing || '
                     f'mv -- {stack.shell_quote(path)}.missing {stack.shell_quote(path)}', label="child-object-restored")

    def retained_read(self, index, label):
        """Central raw read of a retained revision's object under its own checkpoint handle."""
        child = self.children[index]
        receipt = {"repository_id": child["repository_id"], "binding_generation": child["binding_generation"],
                   "retention_handle": child["handles"][label]}
        return fx.facts(self.retained_object(receipt, child["pins"][label], child["objects"][label]))

    def offline_children(self):
        for child in self.children:
            upstream = stack.shell_quote(child["upstream"])
            self.compose("exec", "-T", "aq-git", "sh", "-ec", f"test ! -d {upstream} || mv {upstream} {upstream}.offline",
                         label="child-upstream-offline")

    def online_children(self):
        for child in self.children:
            upstream = stack.shell_quote(child["upstream"])
            self.compose("exec", "-T", "aq-git", "sh", "-ec", f"test ! -d {upstream}.offline || mv {upstream}.offline {upstream}",
                         label="child-upstream-online")

    def upstreams_present(self):
        out = self.compose("exec", "-T", "aq-git", "sh", "-c",
                           " ".join(f"test -d {stack.shell_quote(c['upstream'])} && echo {c['index']};"
                                    for c in self.children) + " true", label="child-upstreams")
        return [int(x) for x in out.split()]

    def clear_cache(self, worker):
        """Empty a stopped worker's Git object cache (keeping its directory), so its next checkout is cold."""
        if Path(worker["repositories"]).exists():
            self.run(["find", worker["repositories"], "-mindepth", "1", "-delete"], label="child-cold-" + worker["name"])
        return self.repository_bytes(worker)

    def repository_bytes(self, worker):
        return hs.directory_bytes(worker["repositories"]) if Path(worker["repositories"]).exists() else 0


# Shared checks ---------------------------------------------------------------

def check_build(ctx, seen, parent, worker):
    labels = {fx.child_path(i): parent["labels"].get(i, "A") for i in range(parent["count"])}
    ctx.equal({c["path"]: c["label"] for c in seen["children"]}, labels,
              f"{worker['name']} built against exactly the pinned children")
    for child in seen["children"]:
        ctx.check(set(child["refusals"].values()) <= fx.REFUSED,
                  f"{child['path']} refused writes in the sandbox ({child['refusals']})")
    if "checkpoint" in seen:
        ctx.check(len(seen["checkpoint"]) == 40, "the build was recorded as a checkpoint")


def check_mounts(ctx, found, parent):
    ctx.equal(len(found), 1, "one running sandbox per node")
    mounts = found[0]["mounts"]
    for index in range(parent["count"]):
        path = fx.child_path(index)
        child = [m for m in mounts if str(m.get("Destination", "")).rstrip("/").endswith("/" + path)]
        ctx.equal(len(child), 1, f"{path} is one bind mount")
        ctx.equal(child[0].get("RW"), False, f"{path} is mounted read-only")
        ctx.check(not any(m.get("RW") and str(m.get("Destination", "")).startswith(child[0]["Destination"] + "/")
                          for m in mounts), f"nothing writable is mounted below {path}")
    return {m["Destination"]: m["Source"] for m in mounts if m.get("RW") is False}


def check_workspaces(ctx, backend, wire, parent):
    status, body = wire
    ctx.equal(status, 200, "the worker reads its attempt's workspace sources")
    by_project = {w.get("project_id"): w for w in body.get("workspaces", [])}
    for index in range(parent["count"]):
        child = backend.children[index]
        found = by_project.get(child["project_id"], {})
        pin = parent["gitlinks"][child["path"]]
        ctx.equal((found.get("access"), found.get("repository_id"), found.get("binding_generation"),
                   found.get("checkout_head")), ("read", child["repository_id"], child["binding_generation"], pin),
                  f"{child['path']}: repository, generation and exact revision travel together")
        link = found.get("submodule_v1") or {}
        ctx.equal((link.get("parent_commit"), link.get("modules_blob_oid"), link.get("path"), link.get("gitlink_oid")),
                  (parent["commit"], parent["modules_blob"], child["path"], pin),
                  f"{child['path']}: the grant names its parent commit, .gitmodules blob, path and gitlink")


def check_result(ctx, backend, commit, parent, what):
    problems = fx.check_result_tree(backend.result_tree(commit), parent["count"], parent["labels"],
                                    {c["index"]: c["pins"] for c in backend.children}, parent["modules_blob"])
    ctx.equal(problems, [], f"{what}: parent-only result with unchanged gitlinks and metadata")


def check_staged(ctx, backend, task, parent, base=None):
    rows = backend.staged_pins(task)
    want = sorted((backend.children[i]["project_id"], parent["gitlinks"][fx.child_path(i)])
                  for i in range(parent["count"]))
    ctx.equal(sorted((r["project_id"], r["gitlink"]) for r in rows), want, "staged pins are the parent's gitlinks")
    ctx.check(all(r["commit"] == r["gitlink"] and r["access"] == "read" for r in rows),
              "each staged source is read-only at exactly its gitlink")
    if base:
        ctx.check(all(r["parent_commit"] == base for r in rows), "staged pins belong to the attempt's parent commit")
    return rows


def record_costs(ctx, backend, workers):
    for worker in workers:
        ctx.measure(worker["name"] + "_store_bytes", backend.store_bytes(worker))
        ctx.measure(worker["name"] + "_git_cache_bytes", backend.repository_bytes(worker))
        ctx.measure(worker["name"] + "_service_peak_rss_bytes", backend.peak_memory(worker))


# Cases -----------------------------------------------------------------------

def pins_1_handoff(ctx):
    b = ctx.backend
    first, second = b.worker("worker-one"), b.worker("worker-two")
    ctx.check(first["node_id"] != second["node_id"], "distinct worker identities")
    ctx.check(b.store(first) != b.store(second) and first["repositories"] != second["repositories"],
              "isolated worker stores and Git caches")
    ctx.measure("docker_runtime", b.docker_runtime())
    parent = b.parent(1, {0: "A"}, "handoff")
    check = b.check(parent)
    ctx.equal([(c["path"], c["status"], c["gitlink_oid"]) for c in check.get("children", [])],
              [(fx.child_path(0), "ready", b.children[0]["pins"]["A"])], "the owner check resolves the mapped child at A")
    ctx.check(b.children[0]["main"] != b.children[0]["pins"]["A"], "child main advanced past the pin")
    b.offline_children()
    ctx.defer("restore child upstreams", b.online_children)
    ctx.equal(b.upstreams_present(), [], "every child upstream is gone before the parent is prepared")
    task = b.task(None, "One read-only child: build, handoff and cold restore")
    ctx.defer("retire task", lambda: b.retire_task(task))
    ctx.defer("stop worker-one", lambda: b.quiesce(first))
    ctx.defer("stop worker-two", lambda: b.quiesce(second))
    b.start(first)
    try:
        attempt = b.wait_running(task, first)
    finally:
        ctx.measure("worker_one_advertised", b.advertised(first))
        ctx.measure("source_feature_evidence", b.feature_lines())
    ctx.equal(attempt["base"], parent["commit"], "worker one starts from the parent commit")
    seen = b.observation(first, "child-first")
    check_build(ctx, seen, parent, first)
    sources = check_mounts(ctx, b.mounts(first), parent)
    check_workspaces(ctx, b, b.workspaces(first, attempt), parent)
    read = b.child_read(first, attempt, 0, "A")
    ctx.equal(read, (200, b.children[0]["objects"]["A"]), "the child asset at A under its own read grant")
    staged = check_staged(ctx, b, task, parent, parent["commit"])
    ctx.measure("worker_one_sandbox_memory", b.container_memory(first))
    ctx.event("built", attempt=attempt["attempt_id"], digest=seen["digest"], mounts=sources, staged=staged)
    handoff = b.graceful_stop(first, attempt)
    ctx.equal(handoff.get("reason"), smoke.HANDOFF_REASON, "owner-stop handoff")
    check_result(ctx, b, handoff["checkpoint_oid"], parent, "handed-off result")
    b.restart_server()
    ctx.event("server_restarted_with_children_offline")
    ctx.equal(b.repository_bytes(second), 0, "worker two has no cached Git objects")
    b.start(second)
    successor = b.wait_running(task, second)
    ctx.equal(successor["base"], handoff["checkpoint_oid"], "the successor starts from the retained result")
    resumed = b.observation(second, "child-successor")
    check_build(ctx, resumed, parent, second)
    ctx.equal(resumed["digest"], seen["digest"], "the cold successor sees the same child bytes")
    check_mounts(ctx, b.mounts(second), parent)
    ctx.equal(b.child_read(second, successor, 0, "A"), (200, b.children[0]["objects"]["A"]),
              "worker two reads A from central custody only")
    check_staged(ctx, b, task, parent)
    ctx.equal(sorted(b.started_attempts(task)), sorted([attempt["attempt_id"], successor["attempt_id"]]),
              "one predecessor and one successor, no duplicate")
    ctx.measure("worker_two_sandbox_memory", b.container_memory(second))
    final = b.graceful_stop(second, successor)
    check_result(ctx, b, final["checkpoint_oid"], parent, "successor result")
    ctx.equal(b.result_file(final["checkpoint_oid"], fx.RESUMED), {"digest": seen["digest"]},
              "the successor's result records the same child digest")
    ctx.event("cold_restored", attempt=successor["attempt_id"], head=final["checkpoint_oid"])
    record_costs(ctx, b, (first, second))


def mixed_retained_c(ctx):
    b = ctx.backend
    second = b.worker("worker-two")
    parent = b.parent(1, {0: "C"}, "handoff")
    ctx.equal(parent["gitlinks"][fx.child_path(0)], b.children[0]["pins"]["C"], "the parent now pins C")
    ctx.check(b.children[0]["pins"]["C"] != b.children[0]["main"], "C is not child main")
    b.offline_children()
    ctx.defer("restore child upstreams", b.online_children)
    task = b.task(None, "Mixed child at C: retained bytes, revocation and repair")
    retired = False
    ctx.defer("retire task", lambda: None if retired else b.retire_task(task))
    ctx.defer("stop worker-two", lambda: b.quiesce(second))
    b.start(second)
    attempt = b.wait_running(task, second)
    seen = b.observation(second, "child-first")
    check_build(ctx, seen, parent, second)
    check_mounts(ctx, b.mounts(second), parent)
    objects = b.children[0]["objects"]
    ctx.equal(b.child_read(second, attempt, 0, "C"), (200, objects["C"]), "C's bytes under the child's own grant")
    ctx.check(b.child_read(second, attempt, 0, "A")[0] in REFUSED_READ, "A cannot be substituted for this assignment")
    ctx.equal(b.retained_read(0, "A"), objects["A"], "A stays in central custody under its own handle")
    hidden = b.hide_object(0, "C")
    ctx.defer("restore the C object", lambda: b.restore_object(hidden))
    ctx.check(b.child_read(second, attempt, 0, "C")[0] != 200, "a missing C object refuses only that read")
    ctx.equal(b.retained_read(0, "A"), objects["A"], "A stays readable while C's bytes are missing")
    b.restore_object(hidden)
    for _ in range(2):
        ctx.equal(b.child_read(second, attempt, 0, "C"), (200, objects["C"]), "repair restores C's exact bytes")
    ctx.equal(b.started_attempts(task), [attempt["attempt_id"]], "repair reuses the assignment, no other pickup")
    b.set_share(0, False)
    ctx.defer("restore the child share", lambda: b.set_share(0, True))
    refused = b.wait_read(second, attempt, 0, "C", want_ok=False)
    ctx.check(refused["status"] in REFUSED_READ, "a revoked share refuses the child read")
    b.set_share(0, True)
    # live.sql fences a grant to its approved project revision. Restoring
    # permissions is another revision, never a resurrection of old authority.
    ctx.check(b.child_read(second, attempt, 0, "C")[0] in REFUSED_READ,
              "restoring permissions cannot revive an obsolete grant")
    b.quiesce(second)
    b.retire_task(task)
    retired = True
    renewed = b.task(None, "Mixed child at C: restored share under a fresh grant")
    ctx.defer("retire restored task", lambda: b.retire_task(renewed))
    # Keep the revoked worker offline. Its stale checkpoint is fenced too.
    first = b.worker("worker-one")
    ctx.defer("stop worker-one", lambda: b.quiesce(first))
    b.start(first)
    fresh = b.wait_running(renewed, first)
    check_build(ctx, b.observation(first, "child-first"), parent, first)
    ctx.equal(b.child_read(first, fresh, 0, "C"), (200, objects["C"]), "fresh grant restores exact C bytes")
    ctx.equal(b.started_attempts(renewed), [fresh["attempt_id"]], "one pickup after share repair")
    handoff = b.graceful_stop(first, fresh)
    check_result(ctx, b, handoff["checkpoint_oid"], parent, "C-pinned result")
    ctx.event("retained_c", attempt=attempt["attempt_id"], renewed=fresh["attempt_id"],
               read_refused=refused["status"], digest=seen["digest"])
    record_costs(ctx, b, (first, second))


def pins_6_concurrent(ctx):
    b = ctx.backend
    first, second = b.worker("worker-one"), b.worker("worker-two")
    parent = b.parent(CHILDREN, {}, "handoff")
    check = b.check(parent)
    ctx.equal(sorted((c["path"], c["status"]) for c in check.get("children", [])),
              sorted((fx.child_path(i), "ready") for i in range(CHILDREN)), "all six mapped children resolve")
    ctx.equal(len({c["project_id"] for c in b.children}), CHILDREN, "six distinct child projects")
    ctx.equal(len({c["repository_id"] for c in b.children}), CHILDREN, "six distinct child repositories")
    b.offline_children()
    ctx.defer("restore child upstreams", b.online_children)
    for worker in (first, second):
        ctx.equal(b.clear_cache(worker), 0, f"{worker['name']} starts with a cold Git cache")
    tasks = [b.task(None, f"Six read-only children: concurrent build {n}") for n in (1, 2)]
    for task in tasks:
        ctx.defer("retire task", lambda task=task: b.retire_task(task))
    for worker in (first, second):
        ctx.defer("stop " + worker["name"], lambda worker=worker: b.quiesce(worker))
        b.start(worker)
    attempts = [b.wait_running_any(task) for task in tasks]
    ctx.equal(len({a["node"] for a in attempts}), 2, "the two builds run on two workers")
    sources = []
    for attempt in attempts:
        worker = b.node_record(attempt["node"])
        seen = b.observation(worker, "child-first")
        check_build(ctx, seen, parent, worker)
        sources.append(check_mounts(ctx, b.mounts(worker), parent))
        check_workspaces(ctx, b, b.workspaces(worker, attempt), parent)
        ctx.measure(worker["name"] + "_sandbox_memory", b.container_memory(worker))
    # Both sandboxes are running now: neither attempt has concluded.
    ctx.equal(sum(len(b.containers(b.node_record(a["node"]))) for a in attempts), 2, "both builds run at once")
    for path in (fx.child_path(i) for i in range(CHILDREN)):
        found = [next(s for d, s in mounts.items() if d.rstrip("/").endswith("/" + path)) for mounts in sources]
        ctx.check(found[0] != found[1], f"{path}: each attempt has its own read-only snapshot")
    for task, attempt in zip(tasks, attempts, strict=True):
        check_staged(ctx, b, task, parent, parent["commit"])
        handoff = b.graceful_stop(b.node_record(attempt["node"]), attempt)
        check_result(ctx, b, handoff["checkpoint_oid"], parent, "six-child result")
        ctx.equal(b.started_attempts(task), [attempt["attempt_id"]], "one attempt per build")
    record_costs(ctx, b, (first, second))


def child_refusals(ctx):
    b = ctx.backend
    first = b.worker("worker-one")
    parent = b.parent(CHILDREN, {}, "conclude")
    b.offline_children()
    ctx.defer("restore child upstreams", b.online_children)
    ctx.defer("stop worker-one", lambda: b.quiesce(first))
    b.start(first)

    def refused_then_once(title, cause, path, break_it, repair):
        break_it()
        task = b.task(None, title)
        ctx.defer("retire task", lambda: b.retire_task(task))
        refusal = b.wait_refusal(task, cause)
        ctx.equal(refusal.get("path"), path, f"{cause} names the child path")
        ctx.check(bool(refusal.get("action")), f"{cause} names the corrective action")
        ctx.equal(b.started_attempts(task), [], f"{cause}: no attempt starts before the repair")
        repair()
        attempt = b.wait_running(task, first)
        # This build concludes at once: its report is read from the pushed result.
        head = b.wait_finished(attempt)
        check_build(ctx, b.result_file(head, fx.OUTPUT), b.current_parent, first)
        check_result(ctx, b, head, b.current_parent, cause + " repaired result")
        ctx.equal(b.started_attempts(task), [attempt["attempt_id"]], f"{cause}: one pickup after the repair")
        ctx.event("refused_then_repaired", cause=cause, path=path, attempt=attempt["attempt_id"])

    refused_then_once("Unmapped child", "submodule_unregistered", fx.child_path(3),
                      lambda: b.unmap(3), lambda: b.remap(3))
    refused_then_once("Revoked child share", "submodule_unauthorized", fx.child_path(4),
                      lambda: b.set_share(4, False), lambda: b.set_share(4, True))
    refused_then_once("Tampered child pin", "submodule_revision_unavailable", fx.child_path(5),
                      lambda: b.parent(CHILDREN, {}, "conclude", tamper=5),
                      lambda: b.parent(CHILDREN, {}, "conclude"))
    ctx.equal(b.current_parent["tamper"], None, "the valid parent is current again")
    ctx.equal(sorted(m["path"] for m in b.mappings()), sorted(fx.child_path(i) for i in range(CHILDREN)),
              "every child is mapped exactly once after the repairs")
    ctx.check(parent["commit"] != b.current_parent["commit"], "the repaired parent is a new commit")


CASES = [
    hs.Case("pins-1-handoff", pins_1_handoff, fixtures=(*smoke.IMAGE_FIXTURE_NAMES, "git", "plain-parent"),
            description="one mixed child at A: build, owner-stop handoff, server restart, cold successor"),
    hs.Case("pins-6-concurrent", pins_6_concurrent, fixtures=(*smoke.IMAGE_FIXTURE_NAMES, "git", "plain-parent"),
            description="six distinct children: concurrent independent builds on two workers"),
    hs.Case("child-refusals", child_refusals, fixtures=(*smoke.IMAGE_FIXTURE_NAMES, "git", "plain-parent"),
            description="unmapped, revoked and tampered children refused before an attempt; one pickup each"),
    hs.Case("mixed-retained-c", mixed_retained_c, fixtures=(*smoke.IMAGE_FIXTURE_NAMES, "git", "plain-parent"),
            description="mixed child at C: own read grant, no A substitution, revoked share and missing object repair"),
]


def summary(record):
    """One line per case for the job log; the evidence file has the rest."""
    lines = []
    for case in record.get("cases", []):
        lines.append(f"M10B_CASE id={case['id']} status={case.get('status')} assertions={case.get('assertions', 0)}")
    lines.append(f"M10B_RUN outcome={record.get('outcome')} cases={len(record.get('cases', []))} "
                 f"assertions={record.get('assertions', 0)}")
    return lines


def main(argv=None, backend=None, fixtures=None):
    argv = sys.argv if argv is None else argv
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--evidence-dir", type=Path, default=os.environ.get("AQ_HANDOFF_EVIDENCE_DIR"))
    options, rest = parser.parse_known_args(argv[1:])
    evidence = options.evidence_dir or Path(tempfile.mkdtemp(prefix="aq-child-pin-evidence-"))
    backend = backend or ImageBackend(evidence_dir=evidence)
    fixtures = fixtures if fixtures is not None else {**smoke.common_fixtures(), **smoke.image_fixtures(os.environ)}
    status = smoke.main([argv[0], *rest, "--evidence-dir", str(evidence)], backend=backend, cases=CASES,
                        evidence_argv=argv, fixtures=fixtures)
    path = evidence / "evidence.json"
    if path.exists():
        for line in summary(json.loads(path.read_text())):
            print(line, flush=True)
    return status


if __name__ == "__main__":
    sys.exit(main())
