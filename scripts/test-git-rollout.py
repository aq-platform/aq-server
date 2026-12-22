#!/usr/bin/env python3
"""Hermetic rollout evidence and protected release identity tests."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock


spec = importlib.util.spec_from_file_location("git_rollout", Path(__file__).with_name("git-rollout.py"))
rollout = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rollout)
CANDIDATE = {"digest": "sha256:" + "a" * 64, "commit": "b" * 40}


class Rollout(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.stages = {name: {"status": "pass", "outcome": "passed", "evidence": {"runtime": "docker_desktop"},
                              "subject": {"candidate": CANDIDATE, "mode": "trusted", "stage": name}}
                       for name in rollout.qualification.STAGES}
        handoff = {"build_node": "first", "restore_node": "second", "child_commit": "e" * 40}
        self.stages["submodule_checkpoint"]["evidence"].update(handoff)
        self.stages["docker_desktop_copyback"]["evidence"]["cold_handoff"] = handoff

    def write(self, *, candidate=CANDIDATE, mode="trusted", filename=CANDIDATE, stages=None):
        path = rollout.qualification.report_path(self.root, filename["digest"])
        path.write_text(json.dumps({"schema": rollout.qualification.SCHEMA, "candidate": candidate,
                                    "mode": mode, "stages": self.stages if stages is None else stages}))

    def statuses(self, mode="trusted"):
        report = rollout.summarize(self.root, CANDIDATE, mode)
        self.assertFalse(report["ordinary"]["qualification_required"])
        return {key: stage["status"] for key, stage in report["pilots"].items()}

    def test_each_pilot_uses_its_own_evidence_and_recovery_rechecks(self):
        logo = self.stages["pinned_logo"]
        logo.update(status="pending", outcome="missing_grant", prerequisite="grant:logo",
                    next_check_at="2026-12-22T19:00:00Z")
        self.write()
        self.assertEqual(self.statuses(), dict(lfs="pending", single_child="pass", six_children="pass", mixed="pending"))
        self.assertEqual(rollout.summarize(self.root, CANDIDATE, "trusted")["live_stages"]["pinned_logo"]["prerequisite"],
                         "grant:logo")
        logo.update(status="pass", outcome="passed", prerequisite=None, next_check_at=None)
        self.write()
        self.assertEqual(set(self.statuses().values()), {"pass"})

    def test_missing_failed_and_linux_stages_remain_independent(self):
        self.stages.pop("pinned_logo")
        self.stages["six_pins"]["status"] = "fail"
        self.stages["submodule_checkpoint"]["evidence"]["runtime"] = "linux_simulation"
        self.write()
        self.assertEqual(self.statuses(), dict(lfs="pending", single_child="pending", six_children="fail", mixed="fail"))

    def test_old_desktop_export_cannot_supply_a_new_handoff(self):
        self.stages["submodule_checkpoint"]["evidence"]["child_commit"] = "f" * 40
        self.write()
        self.assertEqual(self.statuses(), dict(lfs="pass", single_child="pass", six_children="pass", mixed="pending"))

    def test_fixture_passes_never_become_live_evidence(self):
        for stage in self.stages.values():
            stage["subject"]["mode"] = "fixture"
        self.write(mode="fixture")
        self.assertEqual(set(self.statuses(mode="fixture").values()), {"pending"})
        with self.assertRaisesRegex(ValueError, "another candidate, mode or schema"):
            self.statuses()

    def test_report_replay_fails_even_with_a_new_filename(self):
        for candidate in (dict(CANDIDATE, digest="sha256:" + "c" * 64), dict(CANDIDATE, commit="d" * 40)):
            with self.subTest(candidate=candidate):
                self.write(candidate=candidate)
                with self.assertRaisesRegex(ValueError, "another candidate"):
                    self.statuses()

    def test_relabelling_report_or_copying_stage_is_refused(self):
        subject = self.stages["six_pins"]["subject"]
        for replacement in (dict(subject, candidate=dict(CANDIDATE, commit="d" * 40)),
                            dict(subject, mode="fixture"), dict(subject, stage="pinned_logo")):
            with self.subTest(replacement=replacement):
                self.stages["six_pins"]["subject"] = replacement
                self.write()
                with self.assertRaisesRegex(ValueError, "another candidate, mode or stage"):
                    self.statuses()

    def test_missing_report_and_missing_stage_are_pending(self):
        self.assertEqual(set(self.statuses().values()), {"pending"})
        self.write(stages={})
        self.assertEqual(set(self.statuses().values()), {"pending"})

    def test_cli_verifies_receipt_before_consuming_report(self):
        self.write()
        output = self.root / "summary.json"
        argv = ["git-rollout", "--report-dir", str(self.root), "--output", str(output),
                "--commit", CANDIDATE["commit"], "--digest", CANDIDATE["digest"], "--features", "features"]
        receipt = {"server_digest": CANDIDATE["digest"], "run_id": 17, "run_attempt": 2,
                   "supervisor_digest": "sha256:" + "c" * 64}
        with mock.patch("sys.argv", argv), mock.patch.object(rollout.release, "load_receipt", return_value=receipt) as load:
            self.assertEqual(rollout.main(), 0)
            load.assert_called_once_with(CANDIDATE["commit"], "features")
            report = json.loads(output.read_text())
            self.assertEqual(report["release_run"]["run_id"], 17)
            self.assertEqual(report["candidate"], CANDIDATE)
            receipt["server_digest"] = "sha256:" + "d" * 64
            self.assertEqual(rollout.main(), 2)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
