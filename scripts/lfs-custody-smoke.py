#!/usr/bin/env python3
"""Pre-publication LFS checkpoint case on X7's disposable native-worker stack.

This case exercises unpublished history, coordinated server process loss and a
cold successor's head materialization. It does not claim multi-consumer coverage.
Evidence deliberately names that limit; L9's full matrix remains separate.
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
import urllib.error
import urllib.request

import handoff_scenarios as hs
import handoff_stack as stack
import lfs_custody_fixture as asset

smoke = stack.load("handoff_smoke", "handoff-smoke.py")
BASE_FILES = {**hs.PLAIN_BASE, asset.MARKER: "Unpublished LFS custody fixture.\n"}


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


class ImageBackend(stack.ImageBackend):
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
            updated = previous + ('\n[delivery]\n'
                                  'git_http_socket = "/run/aq-git/lfs-boundary.sock"\n'
                                  f'project_allowlist = ["{self.dev.PROJECT}"]\n')
            playbooks = vault / "playbooks.toml"
            if playbooks.exists():
                retained = playbooks.read_text()
                if not retained.startswith(previous):
                    raise hs.ScenarioError("settlement configuration lost its generated prefix")
                playbooks.write_text(updated + retained[len(previous):])
            config.write_text(updated)
            return value

        self.dev.prepare = configured

    def stack_env(self):
        return {**super().stack_env(), "AQ_STACK_D1": "0", "AQ_DEV_REPLACE_OPERATOR_SECTION": "1",
                "AQ_GIT_HTTP_SOCKET": "/run/aq-git/git-http.sock"}

    def identities(self):
        return {**super().identities(), "scenario": "lfs-custody/v1", "crash_point": self.crash_point,
                "scenario_sources": {name: stack.sha_file(hs.ROOT / "scripts" / name) for name in
                                     ("lfs-custody-smoke.py", "lfs_custody_fixture.py", "lfs_custody_gate.py")}}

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

    def profiled(self, command):
        result = super().profiled(command)
        if command == "configure":
            path = self.base / "node/config/native.json"
            document = native_config(json.loads(path.read_text()), self.base / "runtime",
                                     self.base / "node/repositories")
            path.write_text(json.dumps(document))
        return result

    def refresh_sources(self):
        # Immutable source; never bootstrap LFS or refresh from the upstream
        # while demonstrating central custody with that upstream offline.
        return None

    def worker(self, name):
        worker = super().worker(name)
        # Enrollment copies the native template verbatim. Never let two
        # separately enrolled services share node_git's object store.
        node = self.nodes[name]
        path = node.config_dir / "native.json"
        document = json.loads(path.read_text())
        document["node_git"]["repositories"] = str(node.home / "repositories")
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
            return rows[-1] if rows else None
        return self.wait("the grant-backed native attempt", running, stack.RUNNING_S)

    def graceful_stop(self, worker, attempt):
        # X7's managed query requires a source_transfers row. A delivery grant
        # instead records the accepted task-ref head in delivery_pushed_results.
        self.machine_action(worker, "worker.stop")
        if self.crash_point != "none":
            self.interrupt_server(attempt)

        def recorded():
            rows = self.rows("SELECT json_build_object('reason', h.reason, 'node_id', h.node_id, "
                             "'checkpoint_oid', p.head, 'report_id', p.report_id) "
                             "FROM attempt_handoffs h JOIN profiled_result_heads r USING(attempt_id) "
                             "JOIN delivery_pushed_results p USING(attempt_id,report_id) "
                             "WHERE h.attempt_id=:'p0' AND p.head IS NOT NULL",
                             attempt["attempt_id"], label="lfs-handoff")
            return rows[0] if rows else None
        found = self.wait("the pushed result and owner-stop handoff", recorded, stack.HANDOFF_S)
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

    def blob(self, revision, path):
        # Only disposable central repositories. Base64 preserves raw pointer
        # bytes, including the final newline, across the command log interface.
        script = '''set -eu
for objects in $(find /var/lib/aq/git -type d -name objects -prune); do
  dir=${objects%/objects}
  if git --git-dir "$dir" cat-file -e "$1^{commit}" 2>/dev/null; then
    git --git-dir "$dir" cat-file blob "$1:$2" | base64 -w0
    exit 0
  fi
done
exit 1
'''
        out = self.compose("exec", "-T", "aq-git", "sh", "-c", script, "blob", revision, path,
                           label="lfs-pointer-" + revision)
        return base64.b64decode(out.strip(), validate=True)

    def restore_versions(self, worker, attempt, revisions):
        """Cold client under worker two's current grant, never worker one's credential.

        The native worker materializes its head itself. This separate restore
        client verifies historical bytes with the same node's authorized range
        reads, in a fresh directory, using the runtime's real Git executable.
        """
        node = self.nodes[worker["name"]]
        _, grant = self.http(f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}", token=node.credential)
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
            return self.run([str(executable), "-C", str(root), "cat-file", "blob", f"{revision}:{path}"],
                            label="lfs-cold-pointer-" + revision).encode()
        asset.verify_blobs(raw, revisions)
        restored = []
        for label, data in zip(("revision-1", "revision-2"), asset.versions(), strict=True):
            expected = asset.facts(data)
            url = (f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}/workspaces/lfs/"
                   f"{grant['repository_id']}/{expected['sha256']}/object?binding_generation=1"
                   f"&checkout_head={attempt['base']}&size={expected['size']}")
            request = urllib.request.Request(url, headers={"Authorization": "Bearer " + node.credential})
            with urllib.request.urlopen(request, timeout=60) as response:
                content = response.read(expected["size"] + 1)
            if content != data:
                raise hs.ScenarioError(f"cold authorized {label} read differs from the independent fixture bytes")
            path = node.home / "restored" / label / asset.PATH
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            restored.append({"revision": revisions[label], "repository_id": grant["repository_id"],
                             "binding_generation": 1, **asset.facts(path.read_bytes())})
        return restored


def unpublished_checkpoint(ctx):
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
    ctx.check(any(row["receipt"].get("lfs", {}).get("objects") == 2 for row in rows),
              "accepted range includes both distinct objects after the revert")
    ctx.check(any(asset.facts(asset.versions()[1]) in row["missing"] for row in rows),
              "actual missing-object negotiation includes the reverted intermediate asset")
    ctx.equal(asset.verify_blobs(b.blob, seen["revisions"]), seen["objects"], "raw pointer blobs")
    ctx.measure("imports", rows)
    pushes = b.http(b.peer_control)[1]["events"]
    accepted = [event for event in pushes if event["event"] == "task_ref_push" and event["accepted"]]
    ctx.equal(len(accepted), 1, "one accepted task-ref transition")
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
    b.start(second)
    successor = b.wait_running(task, second)
    cold = b.observation("lfs-successor")
    ctx.equal(cold["materialized"], asset.facts(asset.versions()[0]), "cold successor materialized the head")
    ctx.equal(successor["base"], handoff["checkpoint_oid"], "successor starts from retained task ref")
    ctx.event("cold_head_materialized", attempt=successor["attempt_id"], asset_identity=cold["materialized"])
    restored = b.restore_versions(second, successor, seen["revisions"])
    ctx.equal([{key: row[key] for key in ("sha256", "size")} for row in restored], seen["objects"],
              "both retained versions restored through worker two's authorized handles")
    ctx.event("cold_versions_restored", versions=restored)
    ctx.measure("limits", ["Historical restore uses a separate client under worker two's current grant",
                           "Multi-consumer and final-backup coverage is not exercised by this image case"])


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
