#!/usr/bin/env python3
"""Mocked driver tests for the two-worker recovery test.

These run the real cases of scripts/handoff-smoke.py against an in-memory
backend whose repositories, checkpoints and worker stores are real Git and
real directories, then inject faults (lost edits, duplicate settlement, extra
attempts, shared stores, missing diagnostics, failed teardown) that each case
must catch. They are not image results: the image backend is exercised only
where a packaged native runtime exists (see scripts/handoff-smoke.py).
"""
import importlib.util
import io
import json
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
import sys
import tempfile
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import handoff_scenarios as hs  # noqa: E402

spec = importlib.util.spec_from_file_location("handoff_smoke", ROOT / "scripts/handoff-smoke.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


class RecordedBackend:
    """In-memory server and two worker stores; Git objects and files are real."""
    kind = "recorded"

    def __init__(self, root, faults=()):
        self.root = Path(root)
        self.faults = set(faults)
        self.calls = []
        self.workers = {}
        self.tasks = {}
        self.running = {}
        self.clock = 1_000
        self.setup_done = False
        self.torn_down = False
        self.withheld = set()
        self.interrupted = set()

    # lifecycle
    def setup(self, defer):
        self.setup_done = True
        defer(("backend teardown", self.teardown))

    def teardown(self):
        if "teardown_fails" in self.faults:
            raise RuntimeError("could not remove disposable volume")
        self.torn_down = True

    def identities(self):
        return {"server": "sha256:" + "1" * 64, "workers": sorted(w["node_id"] for w in self.workers.values())}

    def diagnostics(self, case):
        return {"case": case, "calls": self.calls[-5:]}

    def now_ms(self):
        self.clock += 1
        return self.clock

    # fixtures
    def repository(self, kind):
        assert kind == "plain"
        self.repo = hs.plain_parent(self.root / ("repo-" + uuid.uuid4().hex[:6]))
        return self.repo

    def worker(self, name):
        store = self.root / ("store-shared" if "shared_store" in self.faults else "store-" + name)
        store.mkdir(exist_ok=True)
        node = "11111111-1111-4111-8111-111111111111" if "shared_identity" in self.faults else str(uuid.uuid4())
        self.workers[name] = {"name": name, "node_id": node, "store": store, "online": False}
        return self.workers[name]

    def store(self, worker):
        return worker["store"]

    def task(self, repo, title, blocked_by=None):
        task = str(uuid.uuid4())
        self.tasks[task] = {"title": title, "blocked_by": blocked_by, "attempts": [], "settlements": [],
                            "candidate": None, "held": None}
        return task

    # workers
    def start(self, worker):
        worker["online"] = True
        self.calls.append(("start", worker["name"]))

    def stop(self, worker):
        worker["online"] = False

    def disconnect(self, worker):
        worker["online"] = False
        for task, (attempt, name) in list(self.running.items()):
            if name == worker["name"]:
                del self.running[task]

    def disconnect_upstream(self):
        self.calls.append(("upstream", "down"))

    def reconnect_upstream(self):
        self.calls.append(("upstream", "up"))

    def restart_server(self):
        self.calls.append(("server", "restart"))

    def eligible(self, task):
        blocker = self.tasks[task]["blocked_by"]
        return blocker is None or bool(self.tasks[blocker]["settlements"])

    def _attempt(self, task, worker, base):
        attempt = {"attempt_id": str(uuid.uuid4()), "node": worker["node_id"], "base": base, "task": task}
        self.tasks[task]["attempts"].append(attempt["attempt_id"])
        self.running[task] = (attempt, worker["name"])
        (worker["store"] / attempt["attempt_id"]).write_bytes(b"x" * 128)
        return attempt

    def wait_running(self, task, worker):
        state = self.tasks[task]
        if task in self.running and self.running[task][1] == worker["name"]:
            return self.running[task][0]
        if not self.eligible(task):
            raise RuntimeError("timed out waiting for an ineligible task")
        blocker, candidate = state["blocked_by"], state["candidate"]
        if candidate and candidate["oid"] in self.withheld:
            raise RuntimeError("timed out: the candidate is unavailable")
        base = self.repo.commits["base"]
        if blocker and "dependent_from_base" not in self.faults:
            base = self.tasks[blocker]["settlements"][0]["oid"]
        elif candidate and "successor_from_base" not in self.faults:
            base = candidate["oid"]
        attempt = self._attempt(task, worker, base)
        if "duplicate_attempt" in self.faults and candidate:
            self.tasks[task]["attempts"].append(str(uuid.uuid4()))
        return attempt

    def checkpoint(self, attempt, files):
        checkout = self.repo.checkout
        hs.git(checkout, "checkout", "--quiet", "--detach", attempt["base"])
        edits = dict(files)
        if "lost_edit" in self.faults:
            edits.pop(next(iter(edits)))
        oid = hs.commit(checkout, "Managed checkpoint", edits)
        candidate = {"oid": oid, "operation_id": str(uuid.uuid4())}
        self.tasks[attempt["task"]]["candidate"] = candidate
        return candidate

    def workspace_digest(self, attempt, files):
        found = {}
        for name in files:
            try:
                found[name] = hs.git(self.repo.checkout, "show", f"{attempt['base']}:{name}") + "\n"
            except hs.ScenarioError:
                found[name] = ""
        return hs.tree_digest(found)

    def operation(self, attempt, operation_id):
        return self.tasks[attempt["task"]]["candidate"]["oid"]

    def finish(self, attempt):
        task = attempt["task"]
        if attempt["attempt_id"] in self.interrupted:
            return
        self._settle(task, attempt)

    def _settle(self, task, attempt):
        state = self.tasks[task]
        settlement = {"oid": (state["candidate"] or {}).get("oid", attempt["base"])}
        if not state["settlements"] or "duplicate_settlement" in self.faults:
            state["settlements"].append(settlement)
        self.running.pop(task, None)

    def settlements(self, task):
        return list(self.tasks[task]["settlements"])

    def attempts(self, task):
        return list(self.tasks[task]["attempts"])

    def interrupt_publication(self, attempt):
        self.interrupted.add(attempt["attempt_id"])

    def resume_publication(self, attempt):
        self.interrupted.discard(attempt["attempt_id"])
        self._settle(attempt["task"], attempt)

    def reconcile(self, task):
        if "duplicate_settlement" in self.faults:
            self.tasks[task]["settlements"].append(dict(self.tasks[task]["settlements"][0]))

    def grant(self, attempt):
        return {"binding": {"attempt_id": attempt["attempt_id"]}, "checkout_head": attempt["base"],
                "expires_at_ms": self.clock + 60_000}

    def revoke(self, attempt):
        self.calls.append(("revoke", attempt["attempt_id"]))

    def deliver_grant(self, worker, grant):
        task = next(t for t, s in self.tasks.items() if s["attempts"])
        if "grant_accepted" in self.faults:
            self.tasks[task]["attempts"].append(grant["binding"]["attempt_id"])
            return {"launched": True}
        if "refusal_without_diagnostic" in self.faults:
            return {"launched": False}
        return {"launched": False, "code": "grant_binding_mismatch",
                "diagnostic": {"attempt_id": grant["binding"]["attempt_id"]}}

    def withhold_candidate(self, candidate):
        self.withheld.add(candidate["oid"])

    def restore_candidate(self, candidate):
        self.withheld.discard(candidate["oid"])

    def wait_hold(self, task):
        if "duplicate_attempt_on_hold" in self.faults:
            self.tasks[task]["attempts"].append(str(uuid.uuid4()))
        if "hold_without_diagnostic" in self.faults:
            return {"reason": "handoff_source_unavailable"}
        return {"reason": "handoff_source_unavailable", "responsible": "aq-git", "next_action": "recheck",
                "last_change": "2026-12-19T00:00:00Z"}

    def transfers(self, task):
        return {"bundles": 1, "bytes": 1024}

    def receipts(self, task):
        return len(self.tasks[task]["attempts"])

    def store_bytes(self, worker):
        return hs.directory_bytes(worker["store"])

    def peak_memory(self, worker):
        return 64 << 20


def run(directory, args, faults=(), backend_class=RecordedBackend, **kwargs):
    backend = backend_class(directory, faults)
    evidence = Path(directory) / "evidence"
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        status = smoke.main(["handoff-smoke", "--evidence-dir", str(evidence), *args], backend=backend, **kwargs)
    record = json.loads((evidence / "evidence.json").read_text()) if (evidence / "evidence.json").exists() else None
    return status, record, backend, out.getvalue() + err.getvalue()


class DriverTest(unittest.TestCase):
    def setUp(self):
        self.directory = self.enterContext(tempfile.TemporaryDirectory())

    def test_every_required_case_passes_against_a_correct_backend(self):
        status, record, backend, _ = run(self.directory, ["--require-all"])
        self.assertEqual(status, 0, record.get("error"))
        self.assertEqual(record["outcome"], "passed")
        self.assertEqual(record["selected"], [case.name for case in smoke.CASES])
        self.assertTrue(all(case["status"] == "passed" and case["assertions"] > 0 for case in record["cases"]))
        self.assertGreaterEqual(record["assertions"], 29)
        self.assertTrue(backend.torn_down)
        self.assertIn("worker-candidate.json", record["release"])
        self.assertIn("git-candidate.json", record["release"])
        self.assertIn("--require-all", record["reproduce"])
        handoff = record["cases"][0]
        self.assertEqual([e["event"] for e in handoff["timeline"]],
                         ["running", "checkpoint", "server_restarted", "resumed", "dependent_picked_up"])
        self.assertIn("worker-one_store_bytes", handoff["measurements"])
        self.assertIn("checkpoint_ms", handoff["measurements"])
        self.assertEqual([t["outcome"] for t in handoff["teardown"]], ["done", "done", "done"])

    def test_case_faults_fail_the_run(self):
        for fault, case in [("lost_edit", "checkpoint-handoff"), ("successor_from_base", "checkpoint-handoff"),
                            ("duplicate_settlement", "interrupted-publication"),
                            ("duplicate_settlement", "checkpoint-handoff"),
                            ("dependent_from_base", "checkpoint-handoff"),
                            ("shared_store", "checkpoint-handoff"), ("shared_identity", "checkpoint-handoff"),
                            ("grant_accepted", "wrong-grant"), ("grant_accepted", "revoked-grant"),
                            ("refusal_without_diagnostic", "wrong-grant"),
                            ("hold_without_diagnostic", "failed-handoff"),
                            ("duplicate_attempt_on_hold", "failed-handoff")]:
            with self.subTest(fault=fault, case=case), tempfile.TemporaryDirectory() as directory:
                status, record, backend, _ = run(directory, ["--case", case], faults=[fault])
                self.assertEqual(status, 1)
                self.assertEqual(record["outcome"], "failed")
                self.assertEqual(record["cases"][0]["status"], "failed")
                self.assertIn("diagnostics", record["cases"][0])
                self.assertTrue(backend.torn_down, "teardown runs on error")

    def test_failed_case_does_not_stop_later_cases_or_teardown(self):
        status, record, backend, _ = run(self.directory, ["--case", "checkpoint-handoff", "--case", "wrong-grant"],
                                         faults=["lost_edit"])
        self.assertEqual(status, 1)
        self.assertEqual([c["status"] for c in record["cases"]], ["failed", "passed"])
        self.assertEqual(record["error"], "failed cases: checkpoint-handoff")
        self.assertTrue(backend.torn_down)
        self.assertTrue(all(t["outcome"] == "done" for t in record["cases"][0]["teardown"]))

    def test_skipped_required_cases_fail_in_ci_mode(self):
        status, record, backend, output = run(self.directory, ["--require-all", "--case", "checkpoint-handoff"])
        self.assertEqual(status, 1)
        self.assertIn("required cases skipped: interrupted-publication", record["error"])
        self.assertFalse(backend.setup_done, "no resource is created")
        self.assertIn("handoff: failed", output)

    def test_unknown_and_empty_selection_fail(self):
        status, record, backend, _ = run(self.directory, ["--case", "no-such-case"])
        self.assertEqual((status, record["error"]), (1, "unknown cases: no-such-case"))
        self.assertFalse(backend.setup_done)
        with tempfile.TemporaryDirectory() as directory:
            status, record, backend, _ = run(directory, [], cases=[])
            self.assertEqual((status, record["error"]), (1, "empty test selection"))
            self.assertFalse(backend.setup_done)

    def test_missing_fixture_fails_before_setup(self):
        fixtures = {**smoke.common_fixtures(), "plain-parent": hs.Fixture("plain-parent", lambda: "remote unavailable")}
        status, record, backend, _ = run(self.directory, ["--case", "wrong-grant"], fixtures=fixtures)
        self.assertEqual(status, 1)
        self.assertIn("missing fixtures: wrong-grant: plain-parent (remote unavailable)", record["error"])
        self.assertFalse(backend.setup_done)
        fixtures = {"git": fixtures["git"]}
        with tempfile.TemporaryDirectory() as directory:
            status, record, _, _ = run(directory, ["--case", "wrong-grant"], fixtures=fixtures)
            self.assertIn("plain-parent (no such fixture is registered)", record["error"])

    def test_case_without_assertions_fails(self):
        cases = [hs.Case("empty", lambda ctx: ctx.event("nothing"))]
        status, record, _, _ = run(self.directory, [], cases=cases, fixtures={})
        self.assertEqual(status, 1)
        self.assertEqual(record["cases"][0]["error"], "empty: made no assertions")
        self.assertEqual(record["assertions"], 0)

    def test_teardown_failure_fails_a_passing_run_and_is_recorded(self):
        status, record, _, _ = run(self.directory, ["--case", "wrong-grant"], faults=["teardown_fails"])
        self.assertEqual(status, 1)
        self.assertEqual(record["outcome"], "failed")
        self.assertEqual(record["error"], "teardown failed")
        self.assertEqual(record["teardown"][0]["outcome"], "failed")

    def test_case_teardown_runs_in_reverse_order_even_when_one_fails(self):
        order = []

        def body(ctx):
            ctx.defer("first", lambda: order.append("first"))
            ctx.defer("broken", lambda: (_ for _ in ()).throw(OSError("busy")))
            ctx.defer("last", lambda: order.append("last"))
            ctx.check(True, "ran")
        status, record, _, _ = run(self.directory, [], cases=[hs.Case("order", body)], fixtures={})
        self.assertEqual(status, 1)
        self.assertEqual(order, ["last", "first"])
        self.assertEqual([t["outcome"] for t in record["cases"][0]["teardown"]], ["done", "failed", "done"])

    def test_backend_setup_error_still_tears_down_and_records(self):
        class Broken(RecordedBackend):
            def setup(self, defer):
                defer(("partial", self.teardown))
                raise OSError("network create failed")
        status, record, backend, _ = run(self.directory, ["--case", "wrong-grant"], backend_class=Broken)
        self.assertEqual(status, 1)
        self.assertEqual(record["error"], "network create failed")
        self.assertTrue(backend.torn_down)
        self.assertIn("traceback", record)

    def test_evidence_is_sanitized(self):
        token = "aq" + "n_" + "Z" * 24

        def body(ctx):
            ctx.event("seen", authorization="Bearer " + token, note="credential " + token)
            ctx.check(True, "ran")
        status, record, _, _ = run(self.directory, [], cases=[hs.Case("secret", body)], fixtures={})
        self.assertEqual(status, 0)
        text = json.dumps(record)
        self.assertNotIn(token, text)
        self.assertEqual(record["cases"][0]["timeline"][0]["authorization"], hs.REDACTED)

    def test_list_and_image_backend_preflight(self):
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(smoke.main(["handoff-smoke", "--list"]), 0)
        self.assertEqual(out.getvalue().split(), [case.name for case in smoke.CASES])
        evidence = Path(self.directory) / "image"
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            status = smoke.main(["handoff-smoke", "--require-all", "--evidence-dir", str(evidence)])
        record = json.loads((evidence / "evidence.json").read_text())
        self.assertEqual(status, 1)
        self.assertIn("native-runtime-image (set AQ_HANDOFF_NATIVE_RUNTIME_IMAGE", record["error"])
        self.assertEqual(record["cases"], [])

    def test_image_fixture_requires_digest_pins(self):
        fixtures = smoke.image_fixtures({"AQ_HANDOFF_NATIVE_RUNTIME_IMAGE": "aq-native:latest",
                                         "AQ_HANDOFF_TEMPLATE_IMAGE": "t@sha256:" + "a" * 64})
        self.assertEqual(fixtures["native-runtime-image"].check(), "AQ_HANDOFF_NATIVE_RUNTIME_IMAGE must be digest-pinned")
        self.assertIsNone(fixtures["sandbox-template-image"].check())


class RepositoryFixtureTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def test_plain_parent_is_reproducible(self):
        one, two = hs.plain_parent(self.root / "a"), hs.plain_parent(self.root / "b")
        self.assertEqual(one.commits["base"], two.commits["base"])
        self.assertEqual(hs.git(one.checkout, "ls-remote", str(one.remote), "refs/heads/main").split()[0],
                         one.commits["base"])

    def test_lfs_fixture_pointer_and_history(self):
        repo = hs.lfs_fixture(self.root)
        data = bytes(range(256)) * 4096
        pointer = hs.git(repo.checkout, "show", f"{repo.commits['revision-1']}:{hs.LFS_PATH}")
        import hashlib
        digest = hashlib.sha256(data).hexdigest()
        self.assertEqual(pointer, f"version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {len(data)}")
        self.assertEqual(len(data), 1048576)
        self.assertEqual(repo.facts["objects"]["revision-1"], {"sha256": digest, "size": 1048576})
        self.assertEqual(repo.facts["objects"]["revision-2"]["size"], 1048576 + len(b"revision 2"))
        stored = repo.checkout / ".git/lfs/objects" / digest[:2] / digest[2:4] / digest
        self.assertEqual(stored.read_bytes(), data)
        self.assertEqual(hs.git(repo.checkout, "show", f"{repo.commits['revert']}:{hs.LFS_PATH}"), pointer)
        self.assertEqual(hs.git(repo.checkout, "show", "HEAD:design/.gitattributes"),
                         "*.bin filter=lfs diff=lfs merge=lfs -text")
        self.assertEqual(repo.facts["blob_oid"], hs.git(repo.checkout, "hash-object", "--stdin",
                                                        input=(pointer + "\n").encode()))

    def test_submodule_fixture_pins_child_a_after_child_advances(self):
        repo = hs.submodule_fixture(self.root)
        tree = hs.git(repo.checkout, "ls-tree", repo.commits["parent"], hs.SUBMODULE_PATH)
        self.assertEqual(tree, f"160000 commit {repo.commits['child-a']}\t{hs.SUBMODULE_PATH}")
        child_main = hs.git(repo.checkout, "ls-remote", str(repo.facts["child_remote"]), "refs/heads/main").split()[0]
        self.assertEqual(child_main, repo.commits["child-b"])
        self.assertNotEqual(repo.commits["child-a"], repo.commits["child-b"])
        modules = hs.git(repo.checkout, "show", f"{repo.commits['parent']}:.gitmodules")
        self.assertIn(f"path = {hs.SUBMODULE_PATH}", modules)

    def test_grant_mutations(self):
        grant = {"binding": {"attempt_id": str(uuid.uuid4())}, "checkout_head": "a" * 40, "expires_at_ms": 9_000}
        wrong = hs.wrong_grant(grant)
        self.assertNotEqual(wrong["binding"]["attempt_id"], grant["binding"]["attempt_id"])
        self.assertEqual(wrong["checkout_head"], "0" * 40)
        self.assertEqual(grant["checkout_head"], "a" * 40, "the original is unchanged")
        revoked = hs.revoked_grant(grant, 5_000)
        self.assertEqual((revoked["expires_at_ms"], revoked["revoked"]), (5_000, True))


if __name__ == "__main__":
    unittest.main()
