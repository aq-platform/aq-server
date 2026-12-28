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
import inspect
import io
import json
import os
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
import subprocess
import sys
import tempfile
import types
import unittest
from unittest.mock import patch
import uuid

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import handoff_scenarios as hs  # noqa: E402

spec = importlib.util.spec_from_file_location("handoff_smoke", ROOT / "scripts/handoff-smoke.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
import handoff_stack as stack  # noqa: E402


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
        self.handoffs = {}
        self.clock = 1_000
        self.setup_done = False
        self.torn_down = False
        self.withheld = False
        # X7d: the fake forge's git transport and each published task's publication.
        self.forge_mode = ("online", False)
        self.publications = {}
        self.receipts_by_operation = {}
        self.revoked = set()
        self.removed = []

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

    # fixtures
    def repository(self, kind):
        published = kind == "published"
        self.repo = hs.plain_parent(self.root / ("repo-" + uuid.uuid4().hex[:6]), "settled" if published else kind)
        if published:
            self.repo.facts.update(project={"project_id": str(uuid.uuid4())}, workspace=str(uuid.uuid4()))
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
                            "predecessor": None, "published": "project" in repo.facts}
        return task

    # workers
    def start(self, worker):
        worker["online"] = True
        self.calls.append(("start", worker["name"]))

    def stop(self, worker):
        worker["online"] = False

    def eligible(self, task):
        blocker = self.tasks[task]["blocked_by"]
        return blocker is None or bool(self.tasks[blocker]["settlements"])

    def _attempt(self, task, worker, base):
        attempt = {"attempt_id": str(uuid.uuid4()), "node": worker["node_id"], "base": base, "task": task}
        self.tasks[task]["attempts"].append(attempt["attempt_id"])
        self.running[task] = (attempt, worker["name"])
        (worker["store"] / attempt["attempt_id"]).write_bytes(b"x" * 128)
        return attempt

    def _candidate(self, task):
        predecessor = self.tasks[task]["predecessor"]
        if predecessor is None:
            return None
        row = self.handoffs[predecessor["attempt_id"]]
        if not row["candidate_oid"]:
            if self.withheld:
                return None
            row["candidate_oid"] = hs.commit(self.repo.checkout, "AQ: handoff", {"handoff.txt": predecessor["attempt_id"]})
        return row["candidate_oid"]

    def wait_running(self, task, worker):
        state = self.tasks[task]
        if task in self.running and self.running[task][1] == worker["name"]:
            return self.running[task][0]
        if not self.eligible(task):
            raise RuntimeError("timed out waiting for an ineligible task")
        blocker = state["blocked_by"]
        base = self.repo.commits["base"]
        if blocker and "dependent_from_base" not in self.faults:
            base = self.tasks[blocker]["settlements"][0]["oid"]
        elif state["predecessor"] is not None:
            candidate = self._candidate(task)
            if candidate is None:
                raise RuntimeError("timed out: the successor is held")
            if "successor_from_base" not in self.faults:
                base = candidate
        attempt = self._attempt(task, worker, base)
        if "duplicate_attempt" in self.faults and state["predecessor"] is not None:
            state["attempts"].append(str(uuid.uuid4()))
        return attempt

    def checkpoint(self, attempt, files):
        checkout = self.repo.checkout
        hs.git(checkout, "checkout", "--quiet", "--detach", attempt["base"])
        edits = dict(files)
        if "lost_edit" in self.faults:
            edits.pop(next(iter(edits)))
        self.saved = hs.commit(checkout, "Managed checkpoint", edits)
        return {"oid": self.saved}

    def graceful_stop(self, worker, attempt):
        worker["online"] = False
        self.running.pop(attempt["task"], None)
        self.tasks[attempt["task"]]["predecessor"] = attempt
        reason = "restart" if "wrong_handoff_reason" in self.faults else "owner_stop"
        checkpoint = attempt["base"] if "wrong_retained_checkpoint" in self.faults else self.saved
        self.handoffs[attempt["attempt_id"]] = {"reason": reason, "node_id": worker["node_id"],
                                                "candidate_oid": None, "checkpoint_oid": checkpoint}
        return dict(self.handoffs[attempt["attempt_id"]])

    def handoff(self, attempt):
        return dict(self.handoffs.get(attempt["attempt_id"], {}))

    def descends(self, oid, ancestor):
        return subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, oid], cwd=self.repo.checkout,
                              capture_output=True).returncode == 0

    def workspace_digest(self, attempt, files):
        found = {}
        for name in files:
            try:
                found[name] = hs.git(self.repo.checkout, "show", f"{attempt['base']}:{name}") + "\n"
            except hs.ScenarioError:
                found[name] = ""
        return hs.tree_digest(found)

    def finish(self, attempt, published=True):
        task = attempt["task"]
        self.running.pop(task, None)
        if self.tasks[task]["published"]:
            self._deliver(task, attempt)
            return
        self._settle(task, attempt)

    def _deliver(self, task, attempt):
        """Delivery's push to the forge in its current mode; online publication merges and settles."""
        mode, once = self.forge_mode
        record = self.publications.setdefault(task, {"landed": [], "dropped": 0, "operations": [], "merged": None,
                                                     "attempt": attempt})
        record["operations"].append(str(uuid.uuid4()))
        if mode == "offline" and "push_lands_offline" not in self.faults:
            record["dropped"] += 1
            return
        head = hs.commit(self.repo.checkout, "AQ: result of " + task, {"result.txt": task})
        record["landed"].append({"mode": mode, "head": head})
        if once:
            self.forge_mode = ("online", False)
        if mode == "lost_reply":
            return
        self._merge(task)

    def _merge(self, task):
        record = self.publications[task]
        if "duplicate_push" in self.faults:
            record["landed"].append(dict(record["landed"][-1]))
        self._settle(task, record["attempt"])
        record["merged"] = self.tasks[task]["settlements"][0]["oid"]

    def _settle(self, task, attempt):
        state = self.tasks[task]
        if not state["settlements"] or "duplicate_settlement" in self.faults:
            owner = state["attempts"][0] if "predecessor_settlement" in self.faults else attempt["attempt_id"]
            state["settlements"].append({"oid": hs.commit(self.repo.checkout, "settled " + task),
                                         "attempt_id": owner})
            if "duplicate_settlement" in self.faults:
                state["settlements"].append(dict(state["settlements"][-1]))

    def settlements(self, task):
        return list(self.tasks[task]["settlements"])

    def attempts(self, task):
        return list(self.tasks[task]["attempts"])

    # X7d publication
    def upstream_mode(self, mode, once=False):
        self.forge_mode = (mode, once)
        return {"mode": mode, "once": once}

    def publication_state(self, task, attempt):
        record = self.publications.get(task, {"landed": [], "dropped": 0, "operations": [], "merged": None})
        landed = record["landed"]
        pulls = [] if not record["merged"] else [{"number": 1, "state": "closed", "merged": True,
                                                  "merge_commit_sha": record["merged"], "head": landed[0]["head"]}]
        return {"branch": landed[-1]["head"] if landed else None, "main": record["merged"], "landed": list(landed),
                "push_requests": len(landed) + record["dropped"], "dropped_push_requests": record["dropped"],
                "pulls": pulls, "show_status": 200, "show": {}, "operations": list(record["operations"])}

    def wait_publication_attempted(self, task, attempt):
        state = self.publication_state(task, attempt)
        if not state["dropped_push_requests"] and "push_lands_offline" not in self.faults:
            raise RuntimeError("timed out waiting for a dropped push")
        return state

    def wait_landed(self, task, attempt):
        state = self.publication_state(task, attempt)
        if not state["landed"]:
            raise RuntimeError("timed out waiting for the push to land")
        return state

    def settled(self, task):
        return [{"attempt_id": s["attempt_id"], "report_id": s["oid"]} for s in self.tasks[task]["settlements"]]

    def wait_settled(self, task):
        if not self.tasks[task]["settlements"]:
            raise RuntimeError(f"timed out waiting for task {task} to settle")
        return self.settled(task)

    def recover_unlanded(self, task, attempt):
        record = self.publications[task]
        path = "redispatch" if "no_automatic_resend" in self.faults else "automatic"
        if self.forge_mode[0] == "online" and not record["merged"]:
            record["landed"].append({"mode": "online", "head": hs.commit(self.repo.checkout, "AQ: re-sent " + task,
                                                                        {"result.txt": task})})
            self._merge(task)
        return {"path": path, "state": self.publication_state(task, attempt),
                **({"receipt": {"state": "queued"}} if path == "redispatch" else {})}

    def reconcile_publication(self, task, attempt, operation_id=None):
        operation_id = operation_id or str(uuid.uuid4())
        record = self.publications[task]
        if operation_id not in self.receipts_by_operation:
            state = "held" if "reconcile_not_published" in self.faults else "published"
            self.receipts_by_operation[operation_id] = {"observation": {"state": state, "receipt": "forge_branch"},
                                                        "operation_id": operation_id}
            if state == "published" and not record["merged"]:
                self._merge(task)
        return {"status": 200, "receipt": dict(self.receipts_by_operation[operation_id]), "operation_id": operation_id,
                "publication_operation_id": record["operations"][-1]}

    def grant(self, attempt, worker):
        if "grant_accepted" in self.faults or (attempt["attempt_id"] in self.tasks[attempt["task"]]["attempts"]
                                               and worker["node_id"] == attempt["node"]
                                               and worker["node_id"] not in self.revoked):
            return {"status": 200}
        if "refusal_without_diagnostic" in self.faults:
            return {"status": 404}
        return {"status": 404, "code": "not_found", "diagnostic": {"attempt_id": attempt["attempt_id"]}}

    def revoke(self, worker):
        self.revoked.add(worker["node_id"])

    def remove_sandboxes(self, worker):
        self.removed.append(worker["name"])

    def retire_task(self, task):
        self.running.pop(task, None)
        self.tasks[task]["retired"] = True

    def withhold_candidate(self):
        self.withheld = True

    def restore_candidate(self):
        self.withheld = False

    def wait_hold(self, task):
        state = self.tasks[task]
        if "duplicate_attempt_on_hold" in self.faults:
            state["attempts"].append(str(uuid.uuid4()))
        hold = {"code": "source_observation", "stage": "initial composition", "reason": "git_service_unavailable"}
        if "hold_without_diagnostic" in self.faults:
            hold.pop("reason")
        return hold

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
        self.assertEqual(record["selected"], [case.name for case in smoke.CASES if case.required])
        self.assertEqual(record["selected"][-2:], ["unlanded-publication", "lost-publication-reply"])
        self.assertTrue(all(case["status"] == "passed" and case["assertions"] > 0 for case in record["cases"]))
        self.assertGreaterEqual(record["assertions"], 29)
        self.assertTrue(backend.torn_down)
        self.assertIn("worker-candidate.json", record["release"])
        self.assertIn("git-candidate.json", record["release"])
        self.assertIn("--require-all", record["reproduce"])
        handoff = record["cases"][0]
        self.assertEqual([e["event"] for e in handoff["timeline"]],
                         ["running", "checkpoint", "handed_off", "resumed", "dependent_picked_up"])
        self.assertIn("graceful_stop_ms", handoff["measurements"])
        self.assertIn("worker-one_store_bytes", handoff["measurements"])
        self.assertIn("checkpoint_ms", handoff["measurements"])
        self.assertEqual([t["outcome"] for t in handoff["teardown"]], ["done", "done"])
        wrong = next(case for case in record["cases"] if case["id"] == "wrong-grant")
        self.assertEqual([t["name"] for t in wrong["teardown"]],
                         ["hand off the held attempt", "retire the held task", "stop worker-one"])
        held = next(task for task in backend.tasks.values() if task["title"] == "wrong grant")
        self.assertEqual(backend.handoffs[held["attempts"][0]]["reason"], "owner_stop")
        revoked = next(case for case in record["cases"] if case["id"] == "revoked-grant")
        # The revoked node's sandbox is removed after its service stops, never before.
        self.assertEqual([t["name"] for t in revoked["teardown"]],
                         ["retire the held task", "stop worker-revoked", "remove the revoked node's sandboxes"])
        self.assertEqual(backend.removed, ["worker-revoked"])

    def test_unlanded_publication_falls_back_to_redispatch(self):
        status, record, _, _ = run(self.directory, ["--case", "unlanded-publication"], faults=["no_automatic_resend"])
        self.assertEqual(status, 0, record.get("error"))
        events = {e["event"]: e for e in record["cases"][0]["timeline"]}
        self.assertEqual(list(events), ["running", "publication_blocked", "publication_recovered", "settled",
                                        "dependent_picked_up"])
        self.assertEqual(events["publication_recovered"]["path"], "redispatch")

    def test_lost_reply_is_reconciled_once(self):
        status, record, backend, _ = run(self.directory, ["--case", "lost-publication-reply"])
        self.assertEqual(status, 0, record.get("error"))
        events = {e["event"]: e for e in record["cases"][0]["timeline"]}
        self.assertEqual(events["push_landed_reply_lost"]["landed"][0]["mode"], "lost_reply")
        self.assertEqual(events["publication_reconciled"]["state"], "published")
        self.assertEqual(len(backend.receipts_by_operation), 1, "the repeated reconcile reuses its operation")

    def test_only_forge_cases_start_the_forge(self):
        chosen = []

        class Backend(RecordedBackend):
            def __init__(self, root, faults=(), evidence_dir=None, publication=False):
                super().__init__(root, faults)
                chosen.append(publication)
        for args, expected in ((["--case", "checkpoint-handoff"], False), (["--case", "lost-publication-reply"], True),
                               (["--require-all"], True)):
            with self.subTest(args=args), tempfile.TemporaryDirectory() as directory, \
                    patch.object(stack, "ImageBackend", lambda evidence_dir, publication: Backend(
                        directory, evidence_dir=evidence_dir, publication=publication)):
                out = io.StringIO()
                with redirect_stdout(out), redirect_stderr(io.StringIO()):
                    smoke.main(["handoff-smoke", "--evidence-dir", str(Path(directory) / "e"), *args],
                               fixtures=None, evidence_argv=["x"])
                self.assertEqual(chosen[-1], expected)

    def test_case_faults_fail_the_run(self):
        for fault, case in [("lost_edit", "checkpoint-handoff"), ("successor_from_base", "checkpoint-handoff"),
                            ("duplicate_settlement", "unlanded-publication"),
                            ("duplicate_settlement", "lost-publication-reply"),
                            ("duplicate_push", "unlanded-publication"),
                            ("duplicate_push", "lost-publication-reply"),
                            ("push_lands_offline", "unlanded-publication"),
                            ("reconcile_not_published", "lost-publication-reply"),
                            ("dependent_from_base", "unlanded-publication"),
                            ("dependent_from_base", "lost-publication-reply"),
                            ("duplicate_settlement", "checkpoint-handoff"),
                            ("dependent_from_base", "checkpoint-handoff"),
                            ("shared_store", "checkpoint-handoff"), ("shared_identity", "checkpoint-handoff"),
                            ("wrong_handoff_reason", "checkpoint-handoff"),
                            ("wrong_retained_checkpoint", "checkpoint-handoff"),
                            ("predecessor_settlement", "checkpoint-handoff"),
                            ("duplicate_attempt", "checkpoint-handoff"),
                            ("successor_from_base", "failed-handoff"),
                            ("duplicate_attempt", "failed-handoff"),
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
        self.assertIn("required cases skipped: wrong-grant, revoked-grant, failed-handoff", record["error"])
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
        login = "aq-handoff-disposable-" + "0f" * 24
        self.assertEqual(hs.sanitize(f"server read {login} once"), f"server read {hs.REDACTED} once")

    def test_failed_ci_run_states_its_cause_in_public_annotations(self):
        saved = os.environ.get("GITHUB_ACTIONS")
        os.environ["GITHUB_ACTIONS"] = "true"
        try:
            status, record, _, output = run(self.directory, ["--case", "checkpoint-handoff"], faults=["lost_edit"])
            with tempfile.TemporaryDirectory() as directory:
                passed, _, _, quiet = run(directory, ["--case", "wrong-grant"])
        finally:
            os.environ.pop("GITHUB_ACTIONS") if saved is None else os.environ.update(GITHUB_ACTIONS=saved)
        self.assertEqual((status, passed), (1, 0))
        self.assertNotIn("::error", quiet, "a passing run adds no annotation")
        lines = [line for line in output.splitlines() if line.startswith("::error ")]
        self.assertTrue(lines[0].startswith("::error title=checkpoint-handoff failed::"), lines)
        self.assertIn(record["cases"][0]["error"].replace("\n", "%0A"), lines[0])
        self.assertIn("events: running, checkpoint, handed_off", lines[0])
        record = {"outcome": "failed", "cases": [{
            "id": "checkpoint-handoff", "status": "failed", "error": "timed out: 100% stuck\nnext",
            "timeline": [], "diagnostics": {
                "nodes": {"worker-one": {"running": True, "log_tail": "x" * 9000 + "\nend"}},
                "server_log_tail": "server, line: 1", "handoffs": [{"reason": "service_stop"}]}}],
            "backend_identities": {"commands": [{"label": "sql", "exit_code": 2}]}}
        lines = smoke.failure_annotations(record)
        self.assertEqual(len(lines), 4)
        self.assertIn("timed out: 100%25 stuck%0Anext", lines[0])
        self.assertIn("failed commands: sql exited 2", lines[0])
        self.assertTrue(lines[1].startswith("::error title=checkpoint-handoff%3A node worker-one (running=True)::..."))
        self.assertLess(len(lines[1]), smoke.ANNOTATION_BYTES + 200)
        self.assertTrue(all("\n" not in line for line in lines))
        self.assertEqual(smoke.failure_annotations({"outcome": "failed", "cases": [], "error": "setup failed"}),
                         ["::error title=handoff run failed::setup failed%0A"])

    def test_list_and_image_backend_preflight(self):
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(smoke.main(["handoff-smoke", "--list"]), 0)
        self.assertEqual(out.getvalue().splitlines(),
                         [case.name + ("" if case.required else " (optional)") for case in smoke.CASES])
        evidence = Path(self.directory) / "image"
        saved = os.environ.pop("AQ_SANDBOX_SOCKET", None)
        try:
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                status = smoke.main(["handoff-smoke", "--require-all", "--evidence-dir", str(evidence)])
        finally:
            if saved is not None:
                os.environ["AQ_SANDBOX_SOCKET"] = saved
        record = json.loads((evidence / "evidence.json").read_text())
        self.assertEqual(status, 1)
        self.assertEqual(record["backend"], "images")
        self.assertIn("sandbox-socket (AQ_SANDBOX_SOCKET is unset", record["error"])
        self.assertEqual(record["cases"], [])
        self.assertFalse((evidence / "logs").exists(), "preflight creates nothing")


class ImageBackendTest(unittest.TestCase):
    """The image backend's pure parts; the stack itself runs only in CI."""

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def test_publication_cases_cannot_reuse_a_previous_main(self):
        backend = stack.ImageBackend(publication=True)
        forge = backend.publication
        forge.seed = lambda name, files, message: "base-" + name
        forge.register = lambda name: {"name": name, "workspace": "workspace-" + name}
        forge.sync = lambda project: True
        a, b = (backend.published_repository() for _ in range(2))
        self.assertNotEqual(a.facts["workspace"], b.facts["workspace"])
        self.assertNotEqual(a.commits["base"], b.commits["base"])
        backend.task_projects["task"] = a.facts["project"]
        forge.events = lambda: []
        forge.refs = lambda name: {"refs/heads/main": "base-" + name}
        forge.pulls = lambda name: []
        forge.show = lambda project, attempt: (200, {})
        self.assertEqual(backend.publication_state("task", "attempt")["main"], a.commits["base"])

    def test_publication_refresh_waits_for_launch_grant(self):
        backend = stack.ImageBackend(publication=True)
        backend.configured = True
        calls = []
        backend.profiled = calls.append
        backend.publication.sync = lambda project: calls.append("forge")
        with patch.object(backend, "query", side_effect=["t", "f"]), patch.object(stack.time, "monotonic", return_value=100):
            backend.refresh_sources()
            self.assertEqual(calls, [])
            backend.publication.projects["repo"] = {}
            backend.refresh_sources()
            self.assertEqual(calls, ["sync", "observe", "forge"])

    def test_phase_timings_include_failed_waits(self):
        backend = stack.ImageBackend()
        with patch.object(stack.time, "monotonic", side_effect=[10, 12, 20, 23]):
            with backend.timed("stack-startup"):
                pass
            with self.assertRaisesRegex(hs.ScenarioError, "missing checkpoint"):
                with backend.timed("wait: checkpoint"):
                    raise hs.ScenarioError("missing checkpoint")
        timings = backend.identities()["timings"]
        self.assertEqual([(t["phase"], t["duration_ms"], t["outcome"]) for t in timings],
                         [("stack-startup", 2000, "passed"), ("wait: checkpoint", 3000, "failed")])
        self.assertTrue(all(t["started_at"] and t["finished_at"] for t in timings))

    def test_teardown_names_leftover_sandbox_and_records_cleanup_evidence(self):
        backend = stack.ImageBackend()
        backend.work = self.root / "work"
        backend.work.mkdir()
        report = {"sandbox_containers_remaining": 1,
                  "sandbox_container_ids_remaining": ["eae699fcdd63"]}
        backend.session = SimpleNamespace(cleanup=lambda: report, commands=[])
        record = []
        self.assertFalse(hs.run_teardown([("sandbox cleanup", backend.teardown)], record))
        self.assertIn("1 sandbox containers remain: eae699fcdd63", record[0]["error"])
        self.assertEqual(backend.identities()["cleanup"], report)
        self.assertFalse(backend.work.exists(), "local teardown still completes")

    def test_teardown_does_not_pass_when_sandbox_inventory_fails(self):
        backend = stack.ImageBackend()
        backend.work = self.root / "work"
        backend.work.mkdir()
        backend.session = SimpleNamespace(cleanup=lambda: {"sandbox_cleanup_error": "inventory failed"})
        with self.assertRaisesRegex(hs.ScenarioError, "inventory failed"):
            backend.teardown()
        self.assertFalse(backend.work.exists())

    def test_only_started_attempts_count_toward_duplicates(self):
        # X7e wrong-grant: two attempts lost the offer race with 409 at proposal and accept.
        backend = stack.ImageBackend.__new__(stack.ImageBackend)
        backend.seen = {}
        rows = [{"attempt_id": "lost-at-proposal", "started": False},
                {"attempt_id": "lost-at-accept", "started": False},
                {"attempt_id": "launched", "started": True}]
        backend.attempt_rows = lambda task: rows
        self.assertEqual(backend.attempts("task"), ["launched"])
        rows.append({"attempt_id": "second", "started": True})
        self.assertEqual(backend.attempts("task"), ["launched", "second"])

    def test_socket_paths_are_checked_before_enrollment(self):
        # X7e revoked-grant: aq-worker-revoked's terminal socket was 105 bytes.
        root = "/tmp/aqh-t3phyzag"
        for name in ("worker-one", "worker-two", "worker-revoked"):
            stack.check_socket_paths(root, stack.Node(name, "/h", root).profile)
        with self.assertRaisesRegex(hs.ScenarioError, "over the 103-byte limit: shorten"):
            stack.check_socket_paths(root, "aq-worker-revoked")

    def test_copied_programs_must_match_the_runtime_identity(self):
        rows = []
        for name, relative_path in stack.COPIED_PROGRAMS.items():
            program = self.root / relative_path
            program.parent.mkdir(parents=True, exist_ok=True)
            program.write_bytes(name.encode())
            rows.append({"name": name, "sha256": hs.sha256(name.encode())})
        identity = {"programs": rows}
        self.assertEqual(set(stack.verify_programs(identity, self.root)), set(stack.COPIED_PROGRAMS))
        (self.root / stack.COPIED_PROGRAMS["git-lfs"]).write_bytes(b"altered")
        with self.assertRaisesRegex(hs.ScenarioError, "git-lfs copied from the runtime differs"):
            stack.verify_programs(identity, self.root)
        (self.root / stack.COPIED_PROGRAMS["git-lfs"]).write_bytes(b"git-lfs")
        (self.root / "aq-worker").write_bytes(b"altered")
        with self.assertRaisesRegex(hs.ScenarioError, "aq-worker copied from the runtime differs"):
            stack.verify_programs(identity, self.root)
        (self.root / "aq-worker").write_bytes(b"aq-worker")
        with self.assertRaisesRegex(hs.ScenarioError, "records no tmux"):
            stack.verify_programs({"programs": [r for r in rows if r["name"] != "tmux"]}, self.root)

    def test_upstream_base_script_replaces_main(self):
        remote = self.root / "remotes/handoff.git"
        saved = stack.UPSTREAM
        stack.UPSTREAM = str(remote)
        try:
            def apply(files, create=False):
                out = subprocess.run(["sh", "-s"], input=stack.base_script(files, "base", create=create), text=True,
                                     capture_output=True, cwd=self.root, env={**os.environ, **hs.GIT_ENV})
                self.assertEqual(out.returncode, 0, out.stderr)
                return out.stdout.strip().splitlines()[-1]
            first = apply(hs.BASES["plain"], create=True)
            tree = hs.git(self.root, "--git-dir", str(remote), "ls-tree", "-r", "--name-only", "main")
            self.assertEqual(tree.split(), sorted(hs.BASES["plain"]))
            second = apply(hs.BASES["settled"])
            self.assertEqual(hs.git(self.root, "--git-dir", str(remote), "rev-parse", "main^"), first)
            self.assertEqual(hs.git(self.root, "--git-dir", str(remote), "rev-parse", "main"), second)
            self.assertEqual(hs.git(self.root, "--git-dir", str(remote), "show", "main:notes/checkpoint.txt") + "\n",
                             hs.PLAIN_EDIT["notes/checkpoint.txt"])
            apply(hs.BASES["plain"])
            tree = hs.git(self.root, "--git-dir", str(remote), "ls-tree", "-r", "--name-only", "main")
            self.assertEqual(tree.split(), sorted(hs.BASES["plain"]), "a later base drops earlier files")
            self.assertFalse(Path(str(remote) + ".work").exists())
        finally:
            stack.UPSTREAM = saved

    def test_export_base_and_node_document(self):
        self.assertEqual(stack.export_base(json.dumps({"base": {"algorithm": "sha1", "hex": "a" * 40}})), "a" * 40)
        self.assertIsNone(stack.export_base("{}"))
        document = stack.node_document("/run/user/1/aq-sandbox/podman.sock", "t:candidate", "sha256:" + "b" * 64)
        self.assertEqual(document["docker_local"]["templates"], [{"image": "t:candidate", "digest": "sha256:" + "b" * 64}])
        self.assertTrue(document["docker_local"]["shared_root_fs"])
        # aq-worker accepts only a digest-pinned template and resolves it through RepoDigests.
        pinned = "localhost/t@sha256:" + "c" * 64
        self.assertEqual(stack.pinned_template(["t:candidate", pinned]), (pinned, "sha256:" + "c" * 64))
        for digests in (None, [], ["t:candidate"], ["t@sha256:short"]):
            with self.assertRaisesRegex(hs.ScenarioError, "no digest-pinned reference"):
                stack.pinned_template(digests)

    def test_images_of_an_earlier_job_are_loaded_only_when_they_are_that_exact_build(self):
        (self.root / "graph.json").write_text(json.dumps({"tag": "built:graph", "image_id": "sha256:one", "inputs": {
            "revision": "a" * 40, "cargo_profile": "ci-image", "cargo_features": ""}}))

        def load(revision="a" * 40, loaded="sha256:one", directory=str(self.root)):
            backend = stack.ImageBackend({"AQ_HANDOFF_IMAGES_DIR": directory} if directory else {})
            backend.session = types.SimpleNamespace(host_images=[])
            commands = []

            def run(argv, **_):
                commands.append(argv[1])
                return revision if argv[0] == "git" else loaded
            backend.run = run
            image = backend.image("graph", "mine:graph", lambda: commands.append("built"))
            return image, commands, backend.session.host_images
        self.assertEqual(load(), ("sha256:one", ["rev-parse", "load", "tag", "image"], ["mine:graph", "built:graph"]))
        self.assertEqual(load(directory=None), ("sha256:one", ["built", "image"], ["mine:graph"]))
        with self.assertRaisesRegex(hs.ScenarioError, "other inputs"):
            load(revision="b" * 40)
        with self.assertRaisesRegex(hs.ScenarioError, "not the built"):
            load(loaded="sha256:two")

    def test_stack_builds_graph_with_project_provisioning(self):
        manifest = json.loads((ROOT / stack.GRAPH_MANIFEST).read_text())
        source, revision = stack.graph_source((ROOT / "compose.dev.yaml").read_text(), manifest)
        self.assertRegex(source, r"^https://github\.com/.+/aq-graph\.git$")
        self.assertEqual(revision, "188f2a2548c16756507c814f8aa5eb11a43ba767")
        updated = {**manifest, "source_revision": "a" * 40}
        self.assertEqual(stack.graph_source((ROOT / "compose.dev.yaml").read_text(), updated)[1], "a" * 40)
        with self.assertRaisesRegex(hs.ScenarioError, "no single aq-graph source"):
            stack.graph_source("services: {}\n", manifest)
        with self.assertRaisesRegex(hs.ScenarioError, "no single aq-graph source"):
            stack.graph_source((ROOT / "compose.dev.yaml").read_text(), {**manifest, "source_revision": "main"})

    def test_fixture_documents_apply_to_the_servers_default_documents(self):
        # The driver copies the server's shipped documents; a changed default must fail here, not in CI.
        folders = {"execution-profiles": "execution", "roles": "roles", "intelligence-profiles": "intelligence"}
        for kind, source, (target, edits) in stack.FIXTURE_DOCUMENTS:
            text = (ROOT / "crates/aq-profiles/defaults" / folders[kind] / f"{source}.md").read_text()
            for old, new in edits:
                self.assertIn(old, text, f"{kind}/{source}")
                text = text.replace(old, new)
            self.assertIn(f"id: {target}\n", text)
            self.assertNotIn("claude |", text.split("## Candidates")[-1] if kind == "intelligence-profiles" else "")
        self.assertEqual(stack.FIXTURE_ENVIRONMENT["AQ_STACK_HARNESS"], "fixture")

    def test_result_media_root_exists_before_the_server_restarts(self):
        # profiled.py configure writes [result_media]; the server opens that root at startup
        # and never creates it, so the driver makes it first (the 2026-12-20 CI failure).
        generated = (ROOT / "scripts/profiled.py").read_text()
        self.assertIn('toml += \'root = "/var/lib/aq/result-media"\\n\'', generated)
        section = self.root / "intelligence.toml"
        section.write_text('[intelligence]\nrevision = 1\n[result_media]\nroot = "/var/lib/aq/result-media"\n')
        self.assertEqual(stack.media_root(section), "/var/lib/aq/result-media")
        for root in ("", "/tmp/media", "/var/lib/aq/../media"):
            section.write_text(f'[result_media]\nroot = "{root}"\n')
            with self.assertRaisesRegex(hs.ScenarioError, "not on the server's /var/lib/aq volume"):
                stack.media_root(section)
        target = self.root / "var lib/aq/result-media"
        for existing in (False, True):
            if existing:
                target.chmod(0o755)
            done = subprocess.run(["sh", "-eu"], input=stack.media_root_script(str(target)), text=True,
                                  capture_output=True)
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual(target.stat().st_mode & 0o777, 0o700)
        configure = inspect.getsource(stack.ImageBackend.configure_execution)
        self.assertLess(configure.index('label="result-media-root"'), configure.index('label="server-with-execution"'))

    def test_template_state_dir_exists_before_the_nodes_register(self):
        # Each node registration validates the enrolled native template: its state_dir must be an
        # existing private 0700 directory. Only node-run.py made it, so in CI (runs 50662773108
        # and 50672101443) neither service node registered and the task was never offered.
        generated = (ROOT / "scripts/profiled.py").read_text()
        self.assertIn('state_dir = NODE / "state"', generated)
        base = (self.root / "stack").resolve()
        native = self.root / "native.json"
        state = base / "node/state"
        native.write_text(json.dumps({"schema_version": 1, "state_dir": str(state)}))
        for existing in (False, True):
            if existing:
                state.chmod(0o755)
            self.assertEqual(stack.template_state_dir(native, base), state)
            self.assertTrue(state.is_dir())
            self.assertEqual(state.stat().st_mode & 0o7777, 0o700)
            self.assertEqual(state.stat().st_uid, os.geteuid())
        for outside in ("relative/state", str(self.root / "elsewhere"), str(base / "node/../../escape")):
            native.write_text(json.dumps({"state_dir": outside}))
            with self.assertRaisesRegex(hs.ScenarioError, "is not inside the stack"):
                stack.template_state_dir(native, base)
        (self.root / "real").mkdir()
        (base / "link").symlink_to(self.root / "real")
        native.write_text(json.dumps({"state_dir": str(base / "link/state")}))
        with self.assertRaisesRegex(hs.ScenarioError, "not a canonical path"):
            stack.template_state_dir(native, base)
        configure = inspect.getsource(stack.ImageBackend.configure_execution)
        self.assertLess(configure.index('self.profiled("configure")'), configure.index("template_state_dir("))
        self.assertLess(configure.index("template_state_dir("), configure.index('self.profiled("apply")'))

    def test_worker_recipe_preserves_bundle_version(self):
        spec = importlib.util.spec_from_file_location("profiled_for_test", ROOT / "scripts/profiled.py")
        profiled = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(profiled)
        for version in ("1", "2"):
            ref = dict(id="aq.claude-docker-local-result-local-recipe", version=version,
                       digest=profiled.sha("recipe bytes"))
            self.assertEqual(profiled.worker_recipe(profiled.Builder(), dict(ref, body="recipe bytes")), ref)

    def generated_native(self):
        """native.json and inventory.json as profiled.py configure writes them (fixture inputs)."""
        spec = importlib.util.spec_from_file_location("profiled_for_test", ROOT / "scripts/profiled.py")
        profiled = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(profiled)
        profiled.NODE = self.root / "node"

        def artifact(name):
            return {"id": name, "version": "1", "digest": profiled.sha(name)}
        program = {"path": "/x", "artifact": artifact("program")}
        node = SimpleNamespace(host=program, tmux=program, scope="fixture scope", template={"digest": "sha256:" + "c" * 64},
                               worker={"docker_local": {"socket": "/run/s.sock", "templates": []}})
        definition = SimpleNamespace(
            runtime=artifact("aq.runtime"), qualification=artifact("aq.runtime-qualification"),
            renderer=artifact("renderer"), adapter=artifact("adapter"), environment=artifact("environment"),
            harness=artifact("harness"), composite={"schema_version": 1})
        refresh = profiled.define_refresh(profiled.Builder(), node, definition)
        files = profiled.node_config_files(node, definition, refresh, "d" * 64)
        for name, text in files.items():
            profiled.private_write(profiled.NODE / "config" / name, text)
        return profiled.NODE / "config/native.json"

    def test_presence_qualification_is_one_the_worker_accepts(self):
        # The pinned aq-worker loads this qualification before each slot registers. profiled.py
        # named it without the namespace suffix, so both slots faulted ("presence qualification
        # identity"), never registered, and the server refused their telemetry with 403 (run 50694307060).
        native = self.generated_native()
        identifier = stack.presence_qualification(native)
        self.assertTrue(identifier.startswith("aq.scoped-material-presence-qualification/"))
        self.assertGreater(len(identifier), len(stack.PRESENCE_PREFIX))
        if "AQ_STACK_INVENTORY_ID" not in os.environ:
            spec = importlib.util.spec_from_file_location("repin_for_test", ROOT / "scripts/repin-template.py")
            repin = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(repin)
            self.assertEqual(repin.INVENTORY, identifier, "repin-template.py selects the generated qualification")
        document = json.loads(native.read_text())

        def broken(change, message):
            changed = json.loads(json.dumps(document))
            change(changed)
            native.write_text(json.dumps(changed))
            with self.assertRaisesRegex(hs.ScenarioError, message):
                stack.presence_qualification(native)
            native.write_text(json.dumps(document))
        for bare in ("aq.scoped-material-presence-qualification", stack.PRESENCE_PREFIX):
            broken(lambda d, bare=bare: d["inventory_reference"].update(id=bare), "namespace")
        broken(lambda d: d["inventory_reference"].update(digest="0" * 64), "differs from its pin")
        broken(lambda d: d.update(inventory_evidence=d["inventory_adapter"]), "another adapter or evidence")
        broken(lambda d: d["runtime"].update(runtime=d["inventory_adapter"]), "another runtime")
        broken(lambda d: d.update(inventory_ttl_ms=60000), "age or TTL")
        configure = inspect.getsource(stack.ImageBackend.configure_execution)
        self.assertLess(configure.index('self.profiled("configure")'), configure.index("presence_qualification("))
        self.assertLess(configure.index("presence_qualification("), configure.index('self.profiled("apply")'))

    def test_pickup_timeout_names_the_node_registration(self):
        backend = stack.ImageBackend()
        backend.wait = lambda title, check, seconds: check()
        backend.attempt_rows = lambda task: []
        node = {"name": "worker-one", "node_id": "worker-one-id"}
        backend.admission = lambda task: (200, {"state": "excluded"})
        inventory = [{"boot_id": "b", "sequence": 1, "expires_at_ms": 2}]
        for rows, shown in (([False], "false"), ([], "null")):
            backend.rows = lambda query, *params, label="sql", rows=rows: (
                rows if label == "node-registered" else inventory if label == "node-inventory" else [])
            with self.assertRaisesRegex(hs.ScenarioError, f"worker-one registered: {shown}; "
                                        r'inventory: \[\{"boot_id": "b".*admission: \[200, \{"state": "excluded"\}\]$'):
                backend.wait_running("task", node)

    def test_pickup_uses_durable_grant_for_a_fast_attempt(self):
        backend = stack.ImageBackend()
        node = {"name": "worker-two", "node_id": "worker-two-id"}
        source = json.dumps({"base": {"hex": "a" * 40}})
        offered = {"attempt_id": "offer-only", "node": node["node_id"], "started": False, "base": source}
        started = {**offered, "attempt_id": "executed", "started": True, "holds_task": False}
        backend.attempt_rows = lambda task: [offered, started]
        backend.wait = lambda title, check, seconds: check()
        self.assertEqual(backend.wait_running("task", node)["attempt_id"], "executed")

    def test_stop_waits_out_the_grace_enrollment_writes(self):
        # aq-worker service enroll always writes shutdown_grace_ms (120000); the driver once
        # meant to lower it only when absent, so it waited 120 s for a 120 s grace.
        enrolled = ('schema_version = 1\nprofile = "aq-worker-one"\nshutdown_grace_ms = 120000\n'
                    '[aq_git]\nbinary = "/x/aq-git"\n')
        self.assertEqual(stack.service_grace_ms(enrolled), 120000)
        self.assertEqual(stack.service_grace_ms('profile = "p"\n'), stack.DEFAULT_GRACE_MS)
        with self.assertRaisesRegex(hs.ScenarioError, "no usable shutdown_grace_ms"):
            stack.service_grace_ms("shutdown_grace_ms = 0\n")
        self.assertGreater(stack.stop_wait_s(120000), 120 + stack.STOP_MARGIN_S)
        self.assertNotIn("write_text", inspect.getsource(stack.ImageBackend.worker),
                         "the driver leaves the enrolled service.toml as written")

    def test_timed_out_waits_name_the_missing_evidence(self):
        backend = stack.ImageBackend()
        backend.wait = lambda title, check, seconds: check()
        node = {"name": "worker-one", "node_id": "worker-one-id"}
        backend.attempt_rows = lambda task: [{"attempt_id": "a1", "node": "other", "started": False, "base": None}]
        backend.admission = lambda task: None
        backend.rows = lambda query, *params, label="sql": [{"code": "no_capacity"}] if label == "task-refusals" else []
        with self.assertRaisesRegex(hs.ScenarioError, r'"attempt_id": "a1".*"exported": false.*no_capacity'):
            backend.wait_running("task", node)
        state = {"handoff": None, "result_head": "r1", "transfers": []}
        backend.stop = lambda worker: None
        backend.machine_action = lambda worker, kind: None
        backend.rows = lambda query, *params, label="sql": [state] if label == "handoff-state" else []
        with self.assertRaisesRegex(hs.ScenarioError, r'handoff evidence so far: .*"handoff": null.*"result_head": "r1"'):
            backend.graceful_stop(node, {"attempt_id": "a1"})
        backend.sandbox_observation = lambda: {"phase": "first"}
        with self.assertRaisesRegex(hs.ScenarioError, r'fixture observation so far: \{"phase": "first"\}'):
            backend.checkpoint({"attempt_id": "a1"}, hs.PLAIN_EDIT)

    def test_fixture_agent_makes_the_edit_the_cases_expect(self):
        spec = importlib.util.spec_from_file_location("handoff_fixture_agent", ROOT / "scripts/handoff-fixture-agent.py")
        agent = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(agent)
        self.assertEqual(agent.EDIT, hs.PLAIN_EDIT)
        self.assertEqual(agent.digest(agent.EDIT), hs.tree_digest(hs.PLAIN_EDIT))
        self.assertEqual(agent.VERSION, stack.TEMPLATE_VERSION)
        self.assertTrue(set(hs.PLAIN_EDIT) <= set(hs.BASES["settled"]))
        self.assertFalse(set(hs.PLAIN_EDIT) - {"value.txt"} & set(hs.BASES["plain"]))

    def test_template_and_ci_wiring(self):
        dockerfile = (ROOT / "Dockerfile.worker").read_text()
        stage = dockerfile.split("FROM checkpoint-template AS handoff-template\n", 1)[1]
        self.assertIn("COPY --chmod=755 scripts/handoff-fixture-agent.py /opt/aq/bin/claude", stage)
        self.assertIn(stack.TEMPLATE_VERSION, stage)
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        job = workflow.split("\n  checkpoint-handoff:\n", 1)[1].split("\n\n  ", 1)[0]
        self.assertIn("needs: [postgres-only, lfs-custody-images]", job)
        self.assertIn("pattern: lfs-custody-images-*", job)
        self.assertIn("merge-multiple: true", job)
        self.assertIn("AQ_HANDOFF_IMAGES_DIR: ${{ runner.temp }}/images", job)
        self.assertIn("scripts/ci-sandbox-socket", job)
        self.assertIn("run: scripts/handoff-smoke --require-all", job)
        self.assertIn("checkpoint-handoff", workflow.split("\n  tests:\n", 1)[1].split("\n\n  ", 1)[0])
        self.assertIn("name: two-worker recovery", job)
        images = workflow.split("\n  lfs-custody-images:\n", 1)[1].split("\n  lfs-custody:\n", 1)[0]
        shared = images.split("AQ_IMAGE_CARGO_FEATURES: ", 1)[1].splitlines()[0]
        self.assertIn(f"AQ_IMAGE_CARGO_FEATURES: {shared}\n", job)
        self.assertIn("scoped_playbooks", shared.split(","))
        # The fixture configures providers only after the first server startup.
        self.assertNotIn("provider_records", shared.split(","))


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
