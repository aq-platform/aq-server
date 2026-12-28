#!/usr/bin/env python3
"""Hermetic tests of scripts/git-rollout.py (X9).

Repositories are generated locally (file:// only) and the control plane is the
driver's fixture. Qualification reports here are hand-written documents in the
X8 schema; nothing here is GitHub, Docker Desktop or production evidence.
"""
import contextlib
import copy
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gr = load("git_rollout", "git-rollout.py")
gq = load("git_qualification", "git-qualification.py")
hs = gr.hs

CANDIDATE = "sha256:" + "ab" * 32
OTHER = "sha256:" + "cd" * 32
COMMIT = "c" * 40


def stage(status="pass", outcome=None, prerequisite=None):
    return {"status": status, "outcome": outcome or ("passed" if status == "pass" else "missing_grant"),
            "prerequisite": prerequisite, "detail": "", "evidence": {}, "checked_at": "2026-12-22T12:00:00Z",
            "checks": 1, "next_check_at": None if status == "pass" else "2026-12-22T13:00:00Z",
            "fingerprint": "sha256:" + "0" * 64}


def report(candidate=CANDIDATE, mode="trusted", commit=COMMIT, **overrides):
    stages = {name: stage() for name in gr.QUAL_STAGES}
    stages.update(overrides)
    return {"schema": gr.QUAL_SCHEMA, "candidate": {"digest": candidate, "commit": commit}, "mode": mode,
            "updated_at": "2026-12-22T12:00:00Z", "stages": stages}


def write(directory, document, name=None):
    path = Path(directory) / (name or f"sha256-{document['candidate']['digest'][7:]}.json")
    path.write_text(json.dumps(document))
    return path


def decisions(doc):
    return {s["stage"]: s["decision"] for s in doc["stages"]}


class UpdaterFixture(unittest.TestCase):
    def test_child_binding_shares_custody_without_scheduling_parent_tasks(self):
        import git_rollout_live as live
        from types import SimpleNamespace
        backend = live.Backend("staged-pins")
        backend.server = "http://localhost"
        backend.dev = SimpleNamespace(PROJECT="parent")
        calls = []
        def http(url, body=None):
            calls.append((url, body))
            return 200, {"binding": {"ceilings": {"permissions": []}}}
        backend.http = http
        backend.bind_child("repo", "child", "source")
        self.assertEqual(calls[1][1]["binding"]["ceilings"]["permissions"],
                         [{"operation": "workspace.share.read", "scope_reference": "project:parent"}])
        self.assertEqual([url for url, _ in calls if url.endswith("/pause")],
                         ["http://localhost/api/projects/child/pause"])

    def test_child_policies_keep_the_pinned_handle_after_main_advances(self):
        import git_rollout_live
        import tomllib
        with tempfile.TemporaryDirectory() as work:
            backend = git_rollout_live.Backend("cold-restore")
            backend.base = Path(work)
            policy = backend.base / "intelligence.toml"
            policy.write_text("[profiled_execution]\nrevision = 1\nprojects = []\n")
            backend.compose = lambda *args, **kwargs: "a" * 40
            backend.git_rpc = lambda *args, **kwargs: None
            backend.bind_child = lambda *args: None
            backend.retain_main = lambda repository: ("a" * 40, repository)
            children = backend.children(2)
            projects = tomllib.loads(policy.read_text())["profiled_execution"]["projects"]
            self.assertEqual(len(projects), 2)
            for child, project in zip(children, projects):
                self.assertEqual(project["project_id"], child["project"])
                self.assertEqual(project["source"]["object"]["hex"], child["head"])
                self.assertEqual(project["retention_handle"], child["repository"])

    def test_hosted_partitions_require_every_live_stage(self):
        import git_rollout_live as live
        import re
        workflow = (live.hs.ROOT / ".github/workflows/ci.yml").read_text().split("  git-rollout-live:", 1)[1]
        selected = re.search(r"case: \[(.*?)\]", workflow)[1].split(", ")
        self.assertCountEqual(selected, [case.name for case in live.CASES + live.PARTITIONS
                                         if case.name != "staged-rollout"])
        self.assertEqual([case.name for case in live.PARTITIONS],
                         ["staged-readers", "staged-pins", "staged-mixed"])
        for name in selected:
            self.assertEqual(live.hs.select(live.CASES + live.PARTITIONS, [name], require_all=False)[0].name, name)

    def test_legacy_profile_claims_only_its_remaining_features(self):
        import git_rollout_live
        from types import SimpleNamespace
        with tempfile.TemporaryDirectory() as work:
            backend = git_rollout_live.Backend("staged-rollout")
            backend.base = Path(work)
            backend.nodes["one"] = SimpleNamespace(home=Path(work), config_dir=Path(work))
            path = Path(work) / "native.json"
            caps = [{"id": name, "version": 1} for name in ("submodule_v1", "lfs_v1")]
            path.write_text(json.dumps({"capabilities": caps, "node_git": {}}))
            backend.runtime_profile({"name": "one"}, lfs_enabled=False)
            native = json.loads(path.read_text())
            self.assertEqual(native["capabilities"], caps[:1])
            self.assertTrue(native["node_git"]["git"].endswith("git-without-lfs"))

    def test_login_import_targets_the_serving_database(self):
        import git_rollout_live
        for case, database, secret in [
            ("cold-restore", "aq_server", "server_database_password"),
            ("upgrade-backup-restore", "aq_server", "server_database_password"),
            ("final-backup-expiry", "agent_q", "postgres_password"),
        ]:
            backend = git_rollout_live.Backend(case)
            calls = {}
            backend.compose = lambda *args, label, **kwargs: calls.update({label: args[-1]})
            backend.import_login()
            self.assertIn(f"postgres://{database}@postgres:5432/{database};", calls["login-import"])
            self.assertIn(f"/run/secrets/{secret})", calls["login-import"])

    def test_engine_uses_the_updater_database_with_distinct_roles(self):
        import git_rollout_live
        with tempfile.TemporaryDirectory() as work:
            git_rollout_live.updater_playbooks(Path(work))
            engine = (Path(work) / "updater-engine.sh").read_text()
            volumes = (Path(work) / "updater-volumes.sh").read_text()
            self.assertIn("-U agent_q -d aq_server", engine)
            self.assertIn("-U aq_playbook -d aq_server", engine)
            self.assertIn("GRANT CONNECT, CREATE ON DATABASE aq_server TO aq_playbook", engine)
            self.assertNotIn("-d agent_q", engine)
            self.assertIn("user=aq_playbook dbname=aq_server ", volumes)


class Gate(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.reports = Path(self.dir.name)

    def tearDown(self):
        self.dir.cleanup()

    def test_constants_match_the_x8_driver(self):
        self.assertEqual(gr.QUAL_SCHEMA, gq.SCHEMA)
        self.assertEqual(set(gr.QUAL_STAGES), set(gq.STAGES))
        self.assertEqual(gr.QUAL_STAGES[0], "pinned_logo")

    def test_without_a_report_only_ordinary_work_is_enabled(self):
        doc = gr.gate(CANDIDATE, self.reports)
        self.assertEqual(decisions(doc), {"ordinary": "enable", "lfs": "pending", "single_child": "pending",
                                          "six_children": "pending", "mixed": "pending", "docker_desktop": "pending"})
        self.assertEqual([p["outcome"] for p in doc["pending_external"]], ["never_checked"] * 5)
        self.assertIsNone(doc["report"])

    def test_trusted_passes_enable_every_stage(self):
        write(self.reports, report())
        doc = gr.gate(CANDIDATE, self.reports, COMMIT)
        self.assertEqual(set(decisions(doc).values()), {"enable"})
        self.assertEqual(doc["pending_external"], [])
        self.assertEqual(doc["report"]["mode"], "trusted")

    def test_missing_desktop_runner_leaves_only_that_stage_pending(self):
        write(self.reports, report(docker_desktop_copyback=stage("pending", "docker_desktop_absent", "docker_desktop")))
        doc = gr.gate(CANDIDATE, self.reports)
        self.assertEqual([s for s, d in decisions(doc).items() if d != "enable"], ["docker_desktop"])
        self.assertEqual(doc["pending_external"], [{"stage": "docker_desktop_copyback",
                                                    "outcome": "docker_desktop_absent",
                                                    "prerequisite": "docker_desktop",
                                                    "next_check_at": "2026-12-22T13:00:00Z"}])

    def test_missing_grant_and_failures_affect_only_the_stages_that_need_them(self):
        write(self.reports, report(six_pins=stage("fail", "stale_pin"),
                                   private_publication=stage("pending", "missing_grant", "grant:o/r")))
        doc = gr.gate(CANDIDATE, self.reports)
        self.assertEqual(decisions(doc), {"ordinary": "enable", "lfs": "pending", "single_child": "enable",
                                          "six_children": "blocked", "mixed": "blocked", "docker_desktop": "enable"})

    def test_an_absent_stage_is_pending(self):
        document = report()
        del document["stages"]["submodule_checkpoint"]
        write(self.reports, document)
        doc = gr.gate(CANDIDATE, self.reports)
        self.assertEqual(decisions(doc)["single_child"], "pending")
        self.assertIn({"stage": "submodule_checkpoint", "outcome": "never_checked", "prerequisite": None,
                       "next_check_at": None}, doc["pending_external"])

    def test_fixture_reports_are_synthetic_and_never_enable(self):
        write(self.reports, report(mode="fixture"))
        doc = gr.gate(CANDIDATE, self.reports)
        self.assertEqual(doc["real"], {})
        self.assertEqual(set(doc["synthetic"]), set(gr.QUAL_STAGES))
        self.assertEqual({d for s, d in decisions(doc).items() if s != "ordinary"}, {"pending"})

    def test_a_replayed_report_cannot_pass_as_another_candidate(self):
        for mode in ("trusted", "fixture"):
            write(self.reports, report(candidate=OTHER, mode=mode), name=f"sha256-{CANDIDATE[7:]}.json")
            with self.assertRaisesRegex(gr.Refused, "replayed report"):
                gr.gate(CANDIDATE, self.reports)
        # The other candidate's own report does not count for this one either.
        (self.reports / f"sha256-{CANDIDATE[7:]}.json").unlink()
        write(self.reports, report(candidate=OTHER))
        self.assertEqual(decisions(gr.gate(CANDIDATE, self.reports))["lfs"], "pending")

    def test_refuses_malformed_input(self):
        cases = {
            "commit": (report(), {"commit": "d" * 40}),
            "schema": (dict(report(), schema="aq-git-qualification-0"), {}),
            "mode": (dict(report(), mode="live"), {}),
            "malformed stage": (report(six_pins=dict(stage(), status="passed")), {}),
            "unknown": (dict(report(), stages={"extra": stage()}), {}),
        }
        for label, (document, kwargs) in cases.items():
            with self.subTest(label):
                write(self.reports, document)
                with self.assertRaises(gr.Refused):
                    gr.gate(CANDIDATE, self.reports, kwargs.get("commit"))
        (self.reports / f"sha256-{CANDIDATE[7:]}.json").write_text("{")
        with self.assertRaises(gr.Refused):
            gr.gate(CANDIDATE, self.reports)
        for bad in ("sha256:AB", "latest", None):
            with self.assertRaises(gr.Refused):
                gr.gate(bad, self.reports)

    def test_cli_exit_codes(self):
        write(self.reports, report(pinned_logo=stage("pending", "missing_runtime", "central_git_lfs")))
        base = ["gate", "--candidate", CANDIDATE, "--report-dir", str(self.reports)]
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(gr.main(base + ["--require", "single_child"]), 0)
            self.assertEqual(gr.main(base + ["--require", "lfs"]), 1)
            self.assertEqual(gr.main(base + ["--require", "nonsense"]), 2)
            self.assertEqual(gr.main(["gate", "--candidate", OTHER[:20], "--report-dir", str(self.reports)]), 2)


class PlaneRules(unittest.TestCase):
    """Negative paths of the fixture control plane outside the drill cases."""

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        root = Path(self.dir.name)
        self.plane = gr.Plane(root / "plane")
        remote, _ = gr.upstream(root, "assets", {"a": "a\n"}, lfs={"x.bin": gr.ASSET_V1})
        self.plane.add_source("assets", remote, caps=(gr.LFS,))
        remote, _ = gr.upstream(root, "ordinary", {"a": "a\n"})
        self.plane.add_source("ordinary", remote)

    def tearDown(self):
        self.dir.cleanup()

    def trusted(self):
        reports = Path(self.dir.name) / "reports"
        reports.mkdir(exist_ok=True)
        write(reports, report())
        return gr.gate(CANDIDATE, reports)

    def test_enable_needs_readers_then_a_real_pass_unless_the_drill_overrides(self):
        with self.assertRaisesRegex(gr.Refused, "enable capable readers"):
            self.plane.enable("lfs", self.trusted())
        self.plane.add_worker("w", (gr.LFS,))
        with self.assertRaisesRegex(gr.Refused, "qualification says pending"):
            self.plane.enable("lfs", gr.pending_gate())
        self.plane.enable("lfs", self.trusted())
        self.assertEqual(self.plane.state["overrides"], {})
        self.plane.enable("lfs", gr.pending_gate(), drill=True)
        self.assertEqual(self.plane.state["overrides"]["lfs"]["real_decision"], "pending")

    def test_recheck_schedule_is_bounded_and_doubles(self):
        task = self.plane.add_task("t", "assets")
        delays = []
        for _ in range(gr.RECHECK_MAX_CHECKS):
            self.plane.tick()
            hold = self.plane.state["tasks"][task]["hold"]
            if hold["next_check_at_ms"] is None:
                break
            delays.append(hold["next_check_at_ms"] - self.plane.now)
            self.plane.advance(delays[-1])
        hours = [d // 3_600_000 for d in delays]
        self.assertEqual(hours[:6], [1, 2, 4, 8, 16, 24])
        self.assertEqual(max(hours), 24)
        self.assertEqual(len(delays), gr.RECHECK_MAX_CHECKS - 1)
        self.assertEqual(self.plane.state["tasks"][task]["attempts"], 0)

    def test_a_changed_cause_is_escalated_again_but_an_unchanged_one_is_not(self):
        task = self.plane.add_task("t", "assets")
        self.plane.tick()
        self.plane.bump_revision()
        self.plane.tick()
        self.assertEqual(len(self.plane.state["escalations"]), 1)
        self.plane.add_worker("legacy", ())
        self.plane.tick()
        self.assertEqual(len(self.plane.state["escalations"]), 2)
        self.assertEqual(self.plane.state["tasks"][task]["hold"]["cause"], "feature_not_enabled")

    def test_handoff_to_an_incapable_worker_fails_and_is_counted(self):
        self.plane.add_worker("w", (gr.LFS,))
        self.plane.add_worker("legacy", ())
        self.plane.enable("lfs", gr.pending_gate(), drill=True)
        task = self.plane.add_task("t", "assets")
        self.plane.tick()
        with self.assertRaises(gr.DrillError):
            self.plane.handoff(task, "w")  # nothing retained yet
        self.plane.state["tasks"][task]["worker"] = "w"
        self.plane.edit(task, {"b": "b\n"}, "edit")
        self.plane.checkpoint(task)
        with self.assertRaises(gr.DrillError):
            self.plane.handoff(task, "legacy")
        self.assertEqual(self.plane.state["metrics"]["failed_handoffs"], 2)

    def test_sweep_refuses_a_source_outside_the_fixture(self):
        self.plane.state["sources"]["ordinary"]["central"] = str(Path(self.dir.name) / "elsewhere.git")
        with self.assertRaisesRegex(gr.Refused, "outside the drill fixture"):
            self.plane.sweep()

    def test_state_survives_a_restart(self):
        task = self.plane.add_task("t", "assets")
        self.plane.tick()
        hold = copy.deepcopy(self.plane.state["tasks"][task]["hold"])
        restarted = self.plane.restart()
        self.assertEqual(restarted.state["tasks"][task]["hold"], hold)
        self.assertFalse(restarted.due(restarted.state["tasks"][task]))


class Drill(unittest.TestCase):
    def run_drill(self, *extra):
        with tempfile.TemporaryDirectory() as evidence, contextlib.redirect_stdout(io.StringIO()):
            status = gr.main(["drill", "--evidence-dir", evidence, *extra])
            return status, json.loads((Path(evidence) / "evidence.json").read_text())

    def test_every_case_passes_and_is_marked_fixture(self):
        status, record = self.run_drill()
        self.assertEqual(status, 0, record.get("error"))
        self.assertEqual(record["mode"], "fixture")
        self.assertEqual([c["id"] for c in record["cases"]], [c.name for c in gr.CASES])
        self.assertTrue(all(c["status"] == "passed" and c["assertions"] >= 5 for c in record["cases"]))
        staged = next(c for c in record["cases"] if c["id"] == "staged-rollout")
        self.assertEqual({o["real_decision"] for o in staged["measurements"]["overrides"].values()}, {"pending"})
        self.assertEqual(record["gate"]["candidate"]["digest"], "sha256:" + "0" * 64)

    def test_a_backup_without_source_references_fails_the_restore_cases(self):
        original = gr.Plane.backup
        with mock.patch.object(gr.Plane, "backup", lambda self, b, e, sources=True: original(self, b, e,
                                                                                               sources=False)):
            status, record = self.run_drill("--case", "cold-restore", "--case", "upgrade-backup-restore")
        self.assertEqual(status, 1)
        self.assertEqual({c["id"]: c["status"] for c in record["cases"]},
                         {"upgrade-backup-restore": "failed", "cold-restore": "failed"})

    def test_a_sweep_that_ignores_live_consumers_fails_the_expiry_case(self):
        def careless(self):
            for record in self.state["handles"].values():
                record["released"] = True
            return original(self)
        original = gr.Plane.sweep
        with mock.patch.object(gr.Plane, "sweep", careless):
            status, record = self.run_drill("--case", "final-backup-expiry")
        self.assertEqual(status, 1)
        self.assertEqual(record["cases"][0]["status"], "failed")

    def test_rollback_that_also_drops_readers_fails(self):
        def drops(self, *stages):
            for worker in self.state["workers"].values():
                worker["caps"] = []
            self.state["stages"].update({s: False for s in stages})
        with mock.patch.object(gr.Plane, "rollback", drops):
            status, record = self.run_drill("--case", "rollback-keeps-readers")
        self.assertEqual(status, 1)

    def test_escalating_every_recheck_fails_the_missing_access_case(self):
        original = gr.Plane.fingerprint
        counter = iter(range(10**6))
        with mock.patch.object(gr.Plane, "fingerprint", lambda self, s: original(self, s) + str(next(counter))):
            status, _ = self.run_drill("--case", "missing-access")
        self.assertEqual(status, 1)

    def test_refuses_a_non_empty_work_directory_and_unknown_cases(self):
        with tempfile.TemporaryDirectory() as work:
            (Path(work) / "keep").write_text("not a fixture")
            status, record = self.run_drill("--work", work)
            self.assertEqual(status, 1)
            self.assertIn("not empty", record["error"])
            self.assertTrue((Path(work) / "keep").exists())
        status, record = self.run_drill("--case", "nonsense")
        self.assertEqual(status, 1)
        self.assertIn("unknown cases", record["error"])

    def test_records_a_candidates_real_decisions(self):
        with tempfile.TemporaryDirectory() as reports:
            write(reports, report(pinned_logo=stage("pending", "missing_runtime", "central_git_lfs")))
            status, record = self.run_drill("--case", "missing-access", "--candidate", CANDIDATE,
                                            "--report-dir", reports)
        self.assertEqual(status, 0)
        self.assertEqual(decisions(record["gate"])["lfs"], "pending")
        self.assertEqual(decisions(record["gate"])["single_child"], "enable")


class Storage(unittest.TestCase):
    def test_disappearing_git_lock_does_not_abort_measurement(self):
        for when in ("before_stat", "after_stat"):
            with self.subTest(when=when), tempfile.TemporaryDirectory() as d:
                root = Path(d)
                stored = root / "stored"
                stored.write_bytes(b"retained bytes")
                (root / "link").symlink_to(stored)
                lock = root / "maintenance.lock"
                lock.touch()
                original = Path.lstat

                def disappearing(path):
                    if path == lock and when == "before_stat":
                        lock.unlink()
                    entry = original(path)
                    if path == lock and when == "after_stat":
                        lock.unlink()
                    return entry

                with mock.patch.object(Path, "lstat", disappearing):
                    self.assertEqual(gr.directory_bytes(root), len(b"retained bytes"))


class Summary(unittest.TestCase):
    def test_rows_from_each_telemetry_source_keep_real_and_synthetic_apart(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            with contextlib.redirect_stdout(io.StringIO()):
                status = gr.main(["drill", "--evidence-dir", str(d / "drill"), "--case", "cold-restore"])
            record = json.loads((d / "drill/evidence.json").read_text())
            self.assertEqual(status, 0, json.dumps(record, indent=2))
            self.assertEqual(record["outcome"], "passed", record)
            self.assertEqual([(c["id"], c["status"]) for c in record["cases"]],
                             [("cold-restore", "passed")], record)
            handoff = {"backend": "images", "cases": [
                {"id": "checkpoint-handoff", "status": "passed", "duration_ms": 41000,
                 "measurements": {"transfers": {"source_exports": 1, "bytes": 2048},
                                  "worker-one_store_bytes": 10, "worker-two_store_bytes": 20,
                                  "worker-one_peak_memory_bytes": 4096}},
                {"id": "failed-handoff", "status": "failed", "duration_ms": 5, "measurements": {}}]}
            (d / "handoff.json").write_text(json.dumps(handoff))
            qual = report(mode="fixture")
            qual["stages"]["pinned_logo"]["evidence"] = {"measurements": {"disk_bytes": 9, "object_kib": 2,
                                                                          "peak_rss_kib": 7, "restore_secs": 1.5}}
            write(d, qual)
            (d / "diag.json").write_text(json.dumps({"generated_at_ms": 10_000, "delivery_dispatch": {
                "lfs_publication_waits": [{"cause": "lfs_remote_denied", "last_change_at_ms": 4_000}]}}))
            doc = gr.summary([d / "drill/evidence.json"], [d / "handoff.json"], [d / f"sha256-{CANDIDATE[7:]}.json"],
                             [d / "diag.json"])
        rows = doc["rows"]
        metrics = {r["metric"] for r in rows}
        self.assertEqual(metrics, {"storage_bytes", "cache_reuse", "transfer_bytes", "peak_memory_kib",
                                   "recovery_latency_ms", "waits", "failed_handoffs"})
        real = [r for r in rows if r["kind"] == "real"]
        self.assertIn({"metric": "failed_handoffs", "value": 1, "source": str(d / "handoff.json"), "kind": "real"}, real)
        self.assertIn({"count": 1, "max_ms": 6000, "causes": ["lfs_remote_denied"]},
                      [r["value"] for r in real if r["metric"] == "waits"])
        self.assertTrue(all(r["kind"] == "synthetic" for r in rows if "sha256-" in r["source"]
                            or "drill" in r["source"]))
        self.assertEqual(doc["real_rows"] + doc["synthetic_rows"], len(rows))


if __name__ == "__main__":
    unittest.main()
