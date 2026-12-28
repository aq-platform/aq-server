#!/usr/bin/env python3
"""Local tests of the packaged direct-child driver (scripts/child-pin-smoke.py).

The cases run against a recorded in-memory backend, then against injected faults
each case must catch: a writable or missing child mount, a sandbox write that
succeeded, committed child files, a moved gitlink or .gitmodules, a duplicate
pickup, an attempt that started before the repair, a substituted pin, a read
that stayed open after revocation or object loss, and failed teardown. Fixture
helpers and the shell the driver runs in aq-git are exercised with real Git.
None of this is a Docker, image or hosted CI result.
"""
from contextlib import redirect_stderr, redirect_stdout
import errno
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import child_pin_fixture as fx  # noqa: E402
import handoff_scenarios as hs  # noqa: E402


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


driver = load("child_pin_smoke", "child-pin-smoke.py")
agent = load("handoff_fixture_agent_child", "handoff-fixture-agent.py")


def oid(*parts):
    return fx.blob_oid("/".join(map(str, parts)).encode())


class Recorded:
    """In-memory server, Git service and two workers. Faults name what goes wrong."""
    kind = "recorded"

    def __init__(self, faults=()):
        self.faults = set(faults)
        self.calls = []
        self.children = [{"index": i, "path": fx.child_path(i), "project_id": f"project-{i}",
                          "repository_id": f"repository-{i}", "binding_generation": 1,
                          "pins": {label: oid("child", i, label) for label, _ in fx.revisions(i)},
                          "objects": {label: fx.facts(data) for label, data in fx.lfs_objects(i).items()}}
                         for i in range(driver.CHILDREN)]
        for child in self.children:
            child["main"] = child["pins"]["B"]
        self.mapped = {c["path"] for c in self.children}
        self.shared = set(range(driver.CHILDREN))
        self.revoked = set()
        self.hidden = set()
        self.online = True
        self.nodes = {}
        self.tasks = {}
        self.running = {}
        self.results = {}
        self.current_parent = None
        self.parent_key = None
        self.serial = 0

    # Runner interface
    def setup(self, defer):
        defer(("tear down the recorded stack", lambda: self.calls.append("teardown")))
        if "teardown" in self.faults:
            defer(("fail", self.fail_teardown))

    def fail_teardown(self):
        raise hs.ScenarioError("teardown failed")

    def identities(self):
        return {"scenario": "child-pin/v1", "calls": len(self.calls)}

    def diagnostics(self, case):
        return {"case": case}

    # Workers
    def worker(self, name):
        if name not in self.nodes:
            self.nodes[name] = {"name": name, "node_id": "node-" + name, "store": "/store/" + name,
                                "repositories": "/repositories/" + name}
        return self.nodes[name]

    def store(self, worker):
        return worker["store"]

    def node_record(self, node_id):
        return next(w for w in self.nodes.values() if w["node_id"] == node_id)

    def start(self, worker):
        self.calls.append("start " + worker["name"])

    def quiesce(self, worker):
        self.calls.append("quiesce " + worker["name"])
        self.running = {k: v for k, v in self.running.items() if v["node"] != worker["node_id"]}

    def docker_runtime(self):
        return {"kind": "recorded"}

    def advertised(self, worker):
        return ["lfs_v1", "submodule_v1"]

    def feature_lines(self):
        return {}

    def store_bytes(self, worker):
        return 0

    def peak_memory(self, worker):
        return 0

    def repository_bytes(self, worker):
        return 0

    def clear_cache(self, worker):
        return 1 if "warm-cache" in self.faults else 0

    def container_memory(self, worker):
        return {}

    def restart_server(self):
        self.calls.append("restart")

    # Parent and owner state
    def parent(self, count, labels, mode, tamper=None):
        key = (count, tuple(sorted(labels.items())), mode, tamper)
        if key == self.parent_key:
            return self.current_parent
        self.serial += 1
        gitlinks = {fx.child_path(i): self.children[i]["pins"][labels.get(i, "A")] for i in range(count)}
        if tamper is not None:
            gitlinks[fx.child_path(tamper)] = "e" * 40
        self.parent_key = key
        self.current_parent = {"commit": oid("parent", self.serial), "count": count, "labels": dict(labels),
                               "mode": mode, "tamper": tamper, "gitlinks": gitlinks,
                               "modules_blob": fx.blob_oid(fx.modules(count).encode())}
        self.calls.append("restart")
        return self.current_parent

    def check(self, parent):
        return {"children": [{"path": p, "status": "ready", "gitlink_oid": g}
                             for p, g in sorted(parent["gitlinks"].items())]}

    def mappings(self):
        return [{"path": p, "mapping_id": "m-" + p} for p in sorted(self.mapped)]

    def unmap(self, index):
        self.mapped.discard(fx.child_path(index))

    def remap(self, index):
        self.mapped.add(fx.child_path(index))

    def set_share(self, index, enabled):
        if not enabled:
            self.revoked.update((key, index) for key in self.running)
        (self.shared.add if enabled else self.shared.discard)(index)

    def offline_children(self):
        self.online = False

    def online_children(self):
        self.calls.append("online")
        self.online = True

    def upstreams_present(self):
        return [0] if "upstream-left" in self.faults else ([] if not self.online else list(range(driver.CHILDREN)))

    def blocked(self):
        parent = self.current_parent
        for i in range(parent["count"]):
            path = fx.child_path(i)
            if path not in self.mapped:
                return "submodule_unregistered", path
            if i not in self.shared:
                return "submodule_unauthorized", path
            if parent["tamper"] == i:
                return "submodule_revision_unavailable", path
        return None

    # Tasks and attempts
    def task(self, repo, title, blocked_by=None):
        task = f"task-{len(self.tasks)}"
        self.tasks[task] = {"attempts": [], "parent": self.current_parent, "title": title}
        return task

    def retire_task(self, task):
        self.calls.append("retire " + task)

    def wait_refusal(self, task, cause):
        found = self.blocked()
        if "early-attempt" in self.faults:
            self.tasks[task]["attempts"].append(task + "-early")
        if found and found[0] == cause:
            return {"code": driver.SUBMODULE_REFUSAL, "cause": cause, "path": found[1], "action": "repair it"}
        raise hs.ScenarioError(f"timed out waiting for the {cause} refusal")

    def wait_running(self, task, worker):
        if self.blocked():
            raise hs.ScenarioError("timed out: the task is refused")
        state = self.tasks[task]
        attempts = state["attempts"]
        base = state["parent"]["commit"] if not attempts else self.results[attempts[-1]]
        attempt = {"attempt_id": f"{task}-attempt-{len(attempts)}", "node": worker["node_id"], "task": task,
                   "base": base}
        attempts.append(attempt["attempt_id"])
        if "duplicate" in self.faults and len(attempts) == 2:
            attempts.append(attempt["attempt_id"] + "-duplicate")
        state["parent"] = self.current_parent if not attempts[:-1] else state["parent"]
        self.running[attempt["attempt_id"]] = attempt
        if state["parent"]["mode"] == "conclude":
            self.finish(attempt)
        return attempt

    def refresh_before_build(self):
        self.calls.append("refresh before build")

    def request_handoff(self, worker):
        self.calls.append("request " + worker["name"])

    def await_handoff(self, worker, attempt):
        self.calls.append("await " + worker["name"])
        return self.graceful_stop(worker, attempt)

    def started_attempts(self, task):
        return list(self.tasks[task]["attempts"])

    def attempt_parent(self, attempt):
        return self.tasks[attempt["task"]]["parent"]

    def report(self, parent):
        children = []
        for i in range(parent["count"]):
            label = parent["labels"].get(i, "A")
            refusal = "written" if "writable" in self.faults else "EROFS"
            children.append({"path": fx.child_path(i), "label": label, "files": fx.expected_tree(i, label),
                             "refusals": {"append": refusal, "create": "EROFS"}})
        return {"children": children, "digest": fx.sha256(json.dumps(children, sort_keys=True).encode())}

    def observation(self, worker, phase):
        attempt = next(a for a in self.running.values() if a["node"] == worker["node_id"])
        report = self.report(self.attempt_parent(attempt))
        if "successor-bytes" in self.faults and phase == "child-successor":
            report["digest"] = "0" * 64
        return {"phase": phase, "checkpoint": oid("checkpoint", attempt["attempt_id"]), **report}

    def containers(self, worker):
        return [a["attempt_id"] for a in self.running.values() if a["node"] == worker["node_id"]]

    def mounts(self, worker):
        found = []
        for attempt in self.running.values():
            if attempt["node"] != worker["node_id"]:
                continue
            parent = self.attempt_parent(attempt)
            mounts = [{"Destination": "/aq/work", "Source": "/w/" + attempt["attempt_id"], "RW": True}]
            for i in range(parent["count"]):
                if "unmounted" in self.faults and i == 0:
                    continue
                source = "/shared" if "shared-snapshot" in self.faults else f"/snap/{attempt['attempt_id']}"
                mounts.append({"Destination": "/aq/work/" + fx.child_path(i), "Source": f"{source}/{i}",
                               "RW": "rw-mount" in self.faults})
            found.append({"container": attempt["attempt_id"], "mounts": mounts})
        return found

    def workspaces(self, worker, attempt):
        parent = self.attempt_parent(attempt)
        rows = []
        for i in range(parent["count"]):
            child = self.children[i]
            pin = parent["gitlinks"][child["path"]]
            rows.append({"project_id": child["project_id"], "access": "read", "repository_id": child["repository_id"],
                         "binding_generation": 2 if "generation" in self.faults else 1, "checkout_head": pin,
                         "submodule_v1": {"parent_commit": parent["commit"], "modules_blob_oid": parent["modules_blob"],
                                          "path": child["path"], "gitlink_oid": pin}})
        return 200, {"workspaces": rows}

    def child_read(self, worker, attempt, index, label):
        parent = self.attempt_parent(attempt)
        pinned = parent["gitlinks"][fx.child_path(index)] == self.children[index]["pins"][label]
        if not pinned and "substitute" not in self.faults:
            return 403, None
        if index not in self.shared and "open-after-revoke" not in self.faults:
            return 403, None
        if index in self.shared and (attempt["attempt_id"], index) in self.revoked and "revived" not in self.faults:
            return 403, None
        if (index, label) in self.hidden and "open-after-missing" not in self.faults:
            return 404, None
        return 200, self.children[index]["objects"][label]

    def wait_read(self, worker, attempt, index, label, want_ok):
        status, found = self.child_read(worker, attempt, index, label)
        if (status == 200) != want_ok:
            raise hs.ScenarioError(f"timed out: read answered {status}")
        return {"status": status, "facts": found}

    def retained_read(self, index, label):
        return self.children[index]["objects"][label]

    def hide_object(self, index, label):
        self.hidden.add((index, label))
        return (index, label)

    def restore_object(self, path):
        self.hidden.discard(path)

    def staged_pins(self, task):
        parent = self.tasks[task]["parent"]
        rows = []
        for i in range(parent["count"]):
            pin = parent["gitlinks"][fx.child_path(i)]
            staged = "f" * 40 if "staged" in self.faults else pin
            rows.append({"project_id": self.children[i]["project_id"], "gitlink": staged, "commit": staged,
                         "access": "read", "parent_commit": parent["commit"]})
        return rows

    def finish(self, attempt):
        head = oid("result", attempt["attempt_id"])
        self.results[attempt["attempt_id"]] = head
        self.results[head] = (self.attempt_parent(attempt), self.report(self.attempt_parent(attempt)))
        self.running.pop(attempt["attempt_id"], None)
        return head

    def graceful_stop(self, worker, attempt):
        return {"reason": "owner_stop", "checkpoint_oid": self.finish(attempt)}

    def wait_finished(self, attempt):
        return self.results[attempt["attempt_id"]]

    def result_tree(self, commit):
        parent, _ = self.results[commit]
        rows = [f"100644 blob {oid('readme')}\tREADME.md",
                f"100644 blob {parent['modules_blob']}\t.gitmodules",
                f"100644 blob {oid('out')}\t{fx.OUTPUT}", f"100644 blob {oid('edit')}\t{fx.PARENT_EDIT}"]
        for path, pin in parent["gitlinks"].items():
            moved = "d" * 40 if "moved-pin" in self.faults else pin
            rows.append(f"160000 commit {moved}\t{path}")
            if "child-files" in self.faults:
                rows.append(f"100644 blob {oid('proof')}\t{path}/proof.txt")
        if "modules" in self.faults:
            rows[1] = f"100644 blob {'c' * 40}\t.gitmodules"
        return rows

    def result_file(self, commit, path):
        _, report = self.results[commit]
        return {"digest": report["digest"]} if path == fx.RESUMED else report


def run(faults=(), args=("--require-all",)):
    backend = Recorded(faults)
    with tempfile.TemporaryDirectory() as directory:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            status = driver.main(["child-pin-smoke.py", *args, "--evidence-dir", directory], backend=backend,
                                 fixtures=driver.smoke.common_fixtures() | {
                                     name: hs.Fixture(name, lambda: None) for name in driver.smoke.IMAGE_FIXTURE_NAMES})
        record = json.loads((Path(directory) / "evidence.json").read_text())
    return status, record, out.getvalue() + err.getvalue(), backend


class DriverTests(unittest.TestCase):
    def test_both_handoffs_requested_before_either_wait(self):
        status, _, output, backend = run(args=("--case", "pins-6-concurrent"))
        self.assertEqual(status, 0, output)
        self.assertEqual(backend.calls.count("refresh before build"), 2)
        self.assertLess(backend.calls.index("request worker-two"), backend.calls.index("await worker-one"))

    def test_slow_preparation_preserves_the_offer_observation(self):
        backend = object.__new__(driver.ImageBackend)
        backend.configured = True
        backend.last_sync = -100
        with patch.object(backend, "query", side_effect=["t", "f"]), patch.object(backend, "profiled") as observe:
            backend.refresh_sources()
            observe.assert_not_called()
            backend.refresh_sources()
            observe.assert_called_once_with("observe")


    def test_every_required_case_passes_with_assertions_and_summary(self):
        status, record, output, backend = run()
        self.assertEqual(status, 0, output)
        self.assertEqual([c["id"] for c in record["cases"]],
                         ["pins-1-handoff", "pins-6-concurrent", "child-refusals", "mixed-retained-c"])
        self.assertTrue(all(c["status"] == "passed" and c["assertions"] > 5 for c in record["cases"]))
        self.assertIn("M10B_RUN outcome=passed cases=4", output)
        self.assertEqual(record["backend_identities"]["scenario"], "child-pin/v1")
        self.assertIn("online", backend.calls, "child upstreams are restored by teardown")
        self.assertIn("teardown", backend.calls)

    def assertFails(self, fault, case, message):
        status, record, output, _ = run({fault})
        self.assertEqual(status, 1, output)
        failed = {c["id"]: c.get("error", "") for c in record["cases"] if c["status"] == "failed"}
        self.assertIn(case, failed, output)
        self.assertIn(message, failed[case])

    def test_a_writable_child_mount_fails(self):
        self.assertFails("rw-mount", "pins-1-handoff", "mounted read-only")

    def test_a_missing_child_mount_fails(self):
        self.assertFails("unmounted", "pins-1-handoff", "deps/shared is one bind mount")

    def test_a_write_the_sandbox_accepted_fails(self):
        self.assertFails("writable", "pins-1-handoff", "refused writes")

    def test_committed_child_files_fail(self):
        self.assertFails("child-files", "pins-1-handoff", "child files were committed")

    def test_a_moved_gitlink_fails(self):
        self.assertFails("moved-pin", "pins-1-handoff", "gitlink is")

    def test_changed_modules_fail(self):
        self.assertFails("modules", "pins-6-concurrent", ".gitmodules changed")

    def test_changed_staged_pins_fail(self):
        self.assertFails("staged", "pins-1-handoff", "staged pins")

    def test_another_binding_generation_fails(self):
        self.assertFails("generation", "pins-1-handoff", "travel together")

    def test_a_duplicate_pickup_fails(self):
        self.assertFails("duplicate", "pins-1-handoff", "no duplicate")

    def test_a_cold_successor_with_other_bytes_fails(self):
        self.assertFails("successor-bytes", "pins-1-handoff", "same child bytes")

    def test_an_upstream_left_online_fails(self):
        self.assertFails("upstream-left", "pins-1-handoff", "upstream is gone")

    def test_a_substituted_pin_fails(self):
        self.assertFails("substitute", "mixed-retained-c", "cannot be substituted")

    def test_a_read_open_after_revocation_fails(self):
        self.assertFails("open-after-revoke", "mixed-retained-c", "timed out")

    def test_a_read_open_after_object_loss_fails(self):
        self.assertFails("open-after-missing", "mixed-retained-c", "missing C object")

    def test_restoration_cannot_revive_an_old_grant(self):
        self.assertFails("revived", "mixed-retained-c", "obsolete grant")

    def test_shared_snapshots_fail(self):
        self.assertFails("shared-snapshot", "pins-6-concurrent", "its own read-only snapshot")

    def test_a_warm_cache_fails(self):
        self.assertFails("warm-cache", "pins-6-concurrent", "cold Git cache")

    def test_an_attempt_before_the_repair_fails(self):
        self.assertFails("early-attempt", "child-refusals", "no attempt starts before the repair")

    def test_failed_teardown_fails_the_run(self):
        status, record, output, _ = run({"teardown"})
        self.assertEqual(status, 1, output)
        self.assertEqual(record["error"], "teardown failed")

    def test_selection_is_explicit_and_complete(self):
        status, record, _, _ = run(args=("--require-all", "--case", "pins-1-handoff"))
        self.assertEqual(status, 1)
        self.assertIn("required cases skipped", record["error"])
        status, record, _, _ = run(args=("--case", "nope"))
        self.assertEqual(status, 1)
        self.assertIn("unknown cases", record["error"])
        status, record, output, _ = run(args=("--case", "child-refusals"))
        self.assertEqual(status, 0, output)
        self.assertEqual(record["selected"], ["child-refusals"])

    def test_list_names_every_required_case(self):
        out = io.StringIO()
        with redirect_stdout(out), tempfile.TemporaryDirectory() as directory:
            self.assertEqual(driver.main(["child-pin-smoke.py", "--list", "--evidence-dir", directory],
                                         backend=Recorded(), fixtures={}), 0)
        self.assertEqual(out.getvalue().split(), [c.name for c in driver.CASES])


class FixtureTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def test_mixed_history_keeps_a_and_c_distinct_from_main(self):
        labels = [label for label, _ in fx.revisions(0)]
        self.assertEqual(labels, ["A", "C", "B"])
        self.assertEqual(fx.expected_tree(0, "A")[fx.LFS_PATH], fx.facts(bytes(range(256)) * 4096))
        self.assertEqual(fx.expected_tree(0, "C")[fx.LFS_PATH]["size"], 256 * 4096 + len(b"revision 2"))
        self.assertNotEqual(dict(fx.revisions(0))["B"]["proof.txt"], dict(fx.revisions(0))["A"]["proof.txt"])
        for index in range(1, driver.CHILDREN):
            self.assertEqual([label for label, _ in fx.revisions(index)], ["A", "B"])
            self.assertEqual(fx.lfs_objects(index), {})
        self.assertEqual(len({fx.child_path(i) for i in range(driver.CHILDREN)}), driver.CHILDREN)

    def test_declaration_identity_is_the_compact_sorted_declaration(self):
        text = '{"keys":{"url":"../private-child0"},"name":"shared","path":"deps/shared"}'
        self.assertEqual(fx.declaration_identity(0), fx.sha256(text.encode()))

    def test_blob_oid_is_gits(self):
        data = fx.modules(6).encode()
        found = subprocess.run(["git", "hash-object", "--stdin"], input=data, capture_output=True, check=True)
        self.assertEqual(fx.blob_oid(data), found.stdout.decode().strip())

    def materialize(self, document):
        work = self.root / "work"
        for child in document["children"]:
            index, label = child["index"], child["label"]
            for name, text in dict(fx.revisions(index))[label].items():
                path = work / child["path"] / name
                path.parent.mkdir(parents=True, exist_ok=True)
                data = fx.asset(2 if label == "C" else 1) if name == fx.LFS_PATH else text.encode()
                path.write_bytes(data)
        return work

    def read_only(self, work, document):
        mounts = [str(work / c["path"]) + "/" for c in document["children"]]
        real = os.open

        def guarded(path, flags, mode=0o777):
            if str(path).startswith(tuple(mounts)) and flags & (os.O_WRONLY | os.O_RDWR):
                raise OSError(errno.EROFS, "read-only file system")
            return real(path, flags, mode)
        return patch.object(fx.os, "open", guarded)

    def test_build_hashes_children_refuses_writes_and_edits_only_the_parent(self):
        document = fx.manifest(6, {0: "C"}, "conclude")
        work = self.materialize(document)
        with self.read_only(work, document):
            report = fx.build(work, document)
            self.assertEqual(fx.resume(work, document)["digest"], report["digest"])
        self.assertEqual([c["label"] for c in report["children"]], ["C"] + ["A"] * 5)
        self.assertTrue(all(c["refusals"] == {"append": "EROFS", "create": "EROFS"} for c in report["children"]))
        self.assertEqual((work / fx.PARENT_EDIT).read_text(), fx.PARENT_EDIT_TEXT)
        self.assertEqual(json.loads((work / fx.OUTPUT).read_text())["digest"], report["digest"])
        self.assertEqual(json.loads((work / fx.RESUMED).read_text()), {"digest": report["digest"]})

    def test_build_refuses_a_writable_mount_other_bytes_and_links(self):
        document = fx.manifest(1, {0: "A"}, "handoff")
        work = self.materialize(document)
        with self.assertRaisesRegex(ValueError, "accepted a write"):
            fx.build(work, document)
        (work / "deps/shared/.aq-write-probe").unlink()
        (work / "deps/shared/proof.txt").write_text("private child 0 revision B\n")
        with self.read_only(work, document), self.assertRaisesRegex(ValueError, "differ from the pinned A"):
            fx.build(work, document)
        (work / "deps/shared/proof.txt").unlink()
        (work / "deps/shared/proof.txt").symlink_to("/etc/hostname")
        with self.read_only(work, document), self.assertRaisesRegex(ValueError, "unexpected link"):
            fx.build(work, document)

    def test_resume_requires_the_parent_edit(self):
        document = fx.manifest(1, {0: "A"}, "handoff")
        work = self.materialize(document)
        with self.read_only(work, document), self.assertRaises(FileNotFoundError):
            fx.resume(work, document)

    def test_manifest_refuses_unknown_modes_and_paths(self):
        with self.assertRaises(ValueError):
            fx.manifest(1, {}, "later")
        for path in ("", "/abs", "a/../b", "a/.git", "./a"):
            with self.assertRaises(ValueError):
                fx.literal(path)

    def run_script(self, script):
        script = script.replace("/var/lib/aq/remotes", str(self.root / "remotes"))
        env = {"PATH": os.environ["PATH"], **hs.GIT_ENV}
        result = subprocess.run(["sh", "-s"], input=script, capture_output=True, text=True, env=env, cwd=self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_child_and_parent_scripts_build_the_pinned_layout(self):
        children = []
        for index in range(driver.CHILDREN):
            out = self.run_script(driver.child_script(index))
            pins = dict(line.split() for line in out.splitlines())
            remote = self.root / "remotes" / f"child-{index}.git"
            self.assertEqual(hs.git(remote, "rev-parse", "main"), pins["B"])
            for label, files in fx.revisions(index):
                for name, text in files.items():
                    self.assertEqual(hs.git(remote, "show", f"{pins[label]}:{name}") + "\n", text)
            children.append({"index": index, "pins": pins})
        parent_remote = hs.init(self.root / "parent.git", bare=True)
        script = driver.parent_script(fx.parent_files(6, {0: "C"}, "handoff"),
                                      {fx.child_path(i): children[i]["pins"]["C" if i == 0 else "A"] for i in range(6)},
                                      "Parent")
        commit = self.run_script(script.replace(driver.stack.UPSTREAM, str(parent_remote))).strip().splitlines()[-1]
        tree = hs.git(parent_remote, "ls-tree", "-r", "--full-tree", commit).splitlines()
        modules = fx.blob_oid(fx.modules(6).encode())
        pins = {c["index"]: c["pins"] for c in children}
        problems = fx.check_result_tree(tree, 6, {0: "C"}, pins, modules)
        # The fixture base has neither the build output nor the parent edit yet.
        self.assertEqual(problems, [f"{fx.OUTPUT} is missing from the parent result",
                                    f"{fx.PARENT_EDIT} is missing from the parent result"])
        self.assertEqual(json.loads(hs.git(parent_remote, "show", f"{commit}:{fx.MANIFEST}"))["mode"], "handoff")

    def test_result_tree_check_names_each_problem(self):
        pins = {0: {"A": "a" * 40, "C": "c" * 40}}
        rows = [f"160000 commit {'a' * 40}\tdeps/shared", f"100644 blob {'1' * 40}\t.gitmodules",
                f"100644 blob {'2' * 40}\t{fx.OUTPUT}", f"100644 blob {'3' * 40}\t{fx.PARENT_EDIT}"]
        self.assertEqual(fx.check_result_tree(rows, 1, {}, pins, "1" * 40), [])
        self.assertIn("gitlink is", fx.check_result_tree(rows, 1, {0: "C"}, pins, "1" * 40)[0])
        found = fx.check_result_tree(rows + [f"100644 blob {'4' * 40}\tdeps/shared/proof.txt"], 1, {}, pins, "9" * 40)
        self.assertEqual(len(found), 2)


class PolicyAndAgentTests(unittest.TestCase):
    def test_replace_policies_replaces_by_project_and_bumps_the_revision(self):
        import tomllib
        text = ('[intelligence]\nrevision = 2\n[profiled_execution]\nrevision = 4\n'
                'projects = [{"project_id" = "parent", "retention_handle" = "old"}]\n'
                'definition_bodies = [{"id" = "kept"}]\n')
        got = tomllib.loads(driver.replace_policies(text, [{"project_id": "parent", "retention_handle": "new"},
                                                           {"project_id": "child", "retention_handle": "c"}]))
        self.assertEqual(got["profiled_execution"]["revision"], 5)
        self.assertEqual(got["profiled_execution"]["projects"], [{"project_id": "parent", "retention_handle": "new"},
                                                                 {"project_id": "child", "retention_handle": "c"}])
        self.assertEqual(got["profiled_execution"]["definition_bodies"], [{"id": "kept"}])
        with self.assertRaisesRegex(hs.ScenarioError, "changed shape"):
            driver.replace_policies(text.replace("revision = 4", "revision  =  4"), [])

    def test_feature_generation_adds_both_source_features(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "profiled.py").write_text(
                "CAPABILITIES=[{'id':'ordinary','version':1}]\ndef configure(): return CAPABILITIES\n")
            raw = subprocess.check_output([sys.executable, "-c", driver.PROFILED_FEATURES, directory, "configure"])
        self.assertEqual([c["id"] for c in json.loads(raw)], ["ordinary", "lfs_v1", "submodule_v1"])

    def test_reusing_worker_keeps_git_probe_inside_its_private_mapping(self):
        backend = driver.ImageBackend.__new__(driver.ImageBackend)
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "worker-one"
            home.mkdir()
            node = SimpleNamespace(home=home, config_dir=home)
            backend.nodes = {"worker-one": node}
            path = home / "native.json"
            path.write_text(json.dumps({"git_root": str(home.parent / "shared"), "node_git": {},
                                       "executor": {"settings": {"host": {"docker_local": {}}}}}))
            with patch.object(driver.stack.ImageBackend, "worker", return_value={}):
                for _ in range(2):
                    backend.worker("worker-one")
                    document = json.loads(path.read_text())
                    mapping = document["executor"]["settings"]["host"]["docker_local"]["workspace_bind_paths"]
                    self.assertEqual(mapping, {"worker_root": str(home), "daemon_root": str(home)})
                    root = Path(document["git_root"])
                    self.assertTrue(root.is_dir())
                    self.assertTrue(root.resolve().is_relative_to(home.resolve()))

    def test_template_copies_the_fixture_beside_the_agent(self):
        dockerfile = (ROOT / "Dockerfile.worker").read_text()
        self.assertIn("COPY scripts/child_pin_fixture.py /opt/aq/bin/child_pin_fixture.py", dockerfile)
        runtime = load("checkpoint_runtime_child", "checkpoint-runtime.py")
        self.assertIn("scripts/child_pin_fixture.py", runtime.CONTEXT_FILES)

    def test_agent_concludes_a_conclude_build_and_records_the_observation(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory) / "work"
            document = fx.manifest(1, {0: "A"}, "conclude")
            (work / fx.MANIFEST).parent.mkdir(parents=True)
            (work / fx.MANIFEST).write_text(json.dumps(document))
            for name, text in dict(fx.revisions(0))["A"].items():
                path = work / "deps/shared" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(fx.asset(1) if name == fx.LFS_PATH else text.encode())
            observation = Path(directory) / "observation.json"
            concluded = []

            class Done(Exception):
                pass

            def conclude(text):
                concluded.append(text)
                raise Done

            real = os.open

            def guarded(path, flags, mode=0o777):
                if "/deps/shared/" in str(path) and flags & os.O_WRONLY:
                    raise OSError(errno.EROFS, "read-only")
                return real(path, flags, mode)
            with patch.object(agent, "record", lambda socket, message: "a" * 40), \
                    patch.object(agent, "conclude", conclude), patch.object(agent, "OBSERVATION", observation), \
                    patch.object(fx.os, "open", guarded), self.assertRaises(Done):
                agent.child_pin("socket", work, fx)
            seen = json.loads(observation.read_text())
            self.assertEqual(seen["phase"], "child-first")
            self.assertEqual(seen["children"][0]["refusals"], {"append": "EROFS", "create": "EROFS"})
            self.assertIn("Outcome: done", concluded[0])
            # A failed build is observable before the agent exits.
            (work / fx.PARENT_EDIT).write_text("lost\n")
            with patch.object(agent, "OBSERVATION", observation), self.assertRaises(ValueError):
                agent.child_pin("socket", work, fx)
            self.assertIn("lost the parent edit", json.loads(observation.read_text())["error"])


if __name__ == "__main__":
    unittest.main()
