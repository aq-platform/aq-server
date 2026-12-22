#!/usr/bin/env python3
"""Hermetic tests of scripts/git-qualification.py (X8).

Every repository is generated locally (file:// remotes, git-lfs file
transfers), GitHub's REST API is a local stub with fake tokens, and Docker and
the checkpoint scenario are fake executables. Nothing here is GitHub or Docker
Desktop evidence.
"""
import copy
import datetime as dt
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("git_qualification", HERE / "git-qualification.py")
gq = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gq)

CANDIDATE = "sha256:" + "ab" * 32
COMMIT = "c" * 40
AT = dt.datetime(2026, 12, 22, 12, 0, tzinfo=dt.timezone.utc)

FAKE_DOCKER = textwrap.dedent('''\
    #!/usr/bin/env python3
    import json, os, shutil, subprocess, sys
    from pathlib import Path
    root = Path(os.environ["FAKE_DOCKER_ROOT"])
    args = sys.argv[1:]
    with open(root / "calls.log", "a") as log:
        log.write(" ".join(args) + "\\n")
    if args[0] == "info":
        system = os.environ.get("FAKE_DOCKER_OS", "")
        sys.exit(1) if system == "down" else print(system)
    elif args[0] == "create":
        name = args[args.index("--name") + 1]
        (root / name).mkdir()
        (root / name / "cmd.json").write_text(json.dumps(args[args.index("-ec") + 1]))
    elif args[0] == "cp":
        src, dst = args[1], args[2]
        if ":" in dst:
            name, _ = dst.split(":", 1)
            shutil.copytree(src, root / name / "work", symlinks=True)
        else:
            name, _ = src.split(":", 1)
            shutil.copytree(root / name / "work", dst, symlinks=True)
            if os.environ.get("FAKE_DOCKER_CORRUPT"):
                with open(Path(dst) / "child" / "asset.bin", "ab") as f:
                    f.write(b"x")
    elif args[0] == "start":
        name = args[-1]
        cmd = json.loads((root / name / "cmd.json").read_text())
        sys.exit(subprocess.run(["sh", "-ec", cmd], env={**os.environ, "AQ_WORK": str(root / name / "work")}).returncode)
    elif args[0] == "rm":
        shutil.rmtree(root / args[-1], ignore_errors=True)
''')

FAKE_SCENARIO = textwrap.dedent('''\
    #!/usr/bin/env python3
    import os, sys
    out = sys.argv[sys.argv.index("--evidence") + 1]
    open(out, "w").write(os.environ["FAKE_SCENARIO"])
''')


def scenario_evidence(**changes):
    ev = {"candidate": {"digest": CANDIDATE, "commit": COMMIT},
          "build_node": "node-a", "restore_node": "node-b", "server_restarted": True,
          "child_commit": "1" * 40, "child_main_after": "2" * 40, "restored_child_commit": "1" * 40,
          "parent_commit": "3" * 40, "restored_parent_commit": "3" * 40,
          "files": {"child/asset.bin": "a" * 64}, "restored_files": {"child/asset.bin": "a" * 64},
          "child_squash": {"squashed": True}, "parent_retry": True, "runtime": "docker_desktop",
          "measurements": {"restore_secs": 1.5}}
    ev.update(changes)
    return json.dumps(ev)


class Fixture(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = Path(tempfile.mkdtemp(prefix="test-git-qualification-"))
        cls.fake = gq.FakeGitHub()
        cls.config, cls.bindings, cls.token_dir, cls.git_base, cls.lfs = gq.build_fixtures(cls.tmp / "fx", cls.fake)
        cls.bin = cls.tmp / "bin"
        cls.bin.mkdir()
        for name, body in (("docker", FAKE_DOCKER), ("scenario", FAKE_SCENARIO)):
            (cls.bin / name).write_text(body)
            (cls.bin / name).chmod(0o755)

    @classmethod
    def tearDownClass(cls):
        cls.fake.close()
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def setUp(self):
        self.case = Path(tempfile.mkdtemp(dir=self.tmp))
        (self.case / "docker").mkdir()
        self.reports = self.case / "reports"
        path = f"{self.bin}:{os.environ['PATH']}"
        self.env = mock.patch.dict(os.environ, {"PATH": path, "FAKE_DOCKER_ROOT": str(self.case / "docker"),
                                                "FAKE_DOCKER_OS": "Docker Desktop",
                                                "FAKE_SCENARIO": scenario_evidence()})
        self.env.start()
        self.addCleanup(self.env.stop)

    def ctx(self, config=None, bindings="default", token_dir="default", scenario=None, lfs="default",
            candidate=CANDIDATE, mode="trusted"):
        return gq.Context(candidate, COMMIT, mode, copy.deepcopy(config or self.config),
                          copy.deepcopy(self.bindings) if bindings == "default" else bindings,
                          self.token_dir if token_dir == "default" else token_dir, self.git_base, self.fake.url,
                          self.lfs if lfs == "default" else lfs, scenario, self.case / "work")

    def run_ctx(self, ctx, stages=gq.STAGES, at=AT, force=False):
        return gq.run_stages(ctx, self.reports, stages, force, at)["stages"]

    def assertOutcome(self, stage, status, outcome, prerequisite=None):
        self.assertEqual((stage["status"], stage["outcome"]), (status, outcome), stage["detail"])
        if prerequisite:
            self.assertEqual(stage["prerequisite"], prerequisite)

    def report_text(self):
        return "".join(p.read_text() for p in self.reports.glob("*.json"))


class CompleteDriver(Fixture):
    def test_every_stage_passes_with_desktop_and_scenario(self):
        os.environ["FAKE_DOCKER_OS"] = "Docker Desktop"
        stages = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")))
        for name in gq.STAGES:
            self.assertOutcome(stages[name], "pass", "passed")
        self.assertEqual(stages["pinned_logo"]["evidence"]["pointer_size"], 131)
        self.assertEqual(stages["pinned_logo"]["evidence"]["size"], 150842)
        self.assertEqual(len(stages["six_pins"]["evidence"]["pins"]), 6)
        downloads = stages["private_publication"]["evidence"]["downloads"]
        self.assertNotEqual(downloads["asset_v1"]["sha256"], downloads["asset_v2"]["sha256"])
        self.assertEqual(stages["docker_desktop_copyback"]["evidence"]["runtime"], "docker_desktop")
        self.assertEqual(stages["docker_desktop_copyback"]["evidence"]["cold_handoff"]["restore_node"], "node-b")
        report = json.loads(next(self.reports.glob("*.json")).read_text())
        self.assertEqual(report["schema"], gq.SCHEMA)
        self.assertEqual(report["candidate"], {"digest": CANDIDATE, "commit": COMMIT})
        self.assertEqual(next(self.reports.glob("*.json")).name, CANDIDATE.replace(":", "-") + ".json")

    def test_linux_daemon_is_never_a_desktop_pass(self):
        os.environ["FAKE_DOCKER_OS"] = "Ubuntu 24.04 LTS"
        stages = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")))
        self.assertOutcome(stages["submodule_checkpoint"], "pending", "docker_desktop_absent")
        stage = stages["docker_desktop_copyback"]
        self.assertOutcome(stage, "pending", "docker_desktop_absent", "docker_desktop")
        self.assertEqual(stage["evidence"]["linux_simulation"]["runtime"], "linux_simulation")
        self.assertIsNotNone(stage["next_check_at"])

    def test_desktop_copyback_without_desktop_cold_handoff_stays_pending(self):
        os.environ["FAKE_DOCKER_OS"] = "Docker Desktop"
        os.environ["FAKE_SCENARIO"] = scenario_evidence(runtime="linux_simulation")
        stages = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")))
        self.assertOutcome(stages["submodule_checkpoint"], "pending", "docker_desktop_absent")
        self.assertOutcome(stages["docker_desktop_copyback"], "pending", "missing_scenario")
        self.assertIn("docker_desktop", stages["docker_desktop_copyback"]["evidence"])

        os.environ["FAKE_SCENARIO"] = scenario_evidence()
        stages = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")), at=AT + dt.timedelta(hours=1))
        self.assertOutcome(stages["submodule_checkpoint"], "pass", "passed")
        self.assertOutcome(stages["docker_desktop_copyback"], "pass", "passed")

    def test_copyback_corruption_fails(self):
        os.environ["FAKE_DOCKER_CORRUPT"] = "1"
        stage = self.run_ctx(self.ctx(), ("docker_desktop_copyback",))["docker_desktop_copyback"]
        self.assertOutcome(stage, "fail", "copyback_mismatch")

    def test_copyback_rechecks_when_checkpoint_changes(self):
        ctx = self.ctx(scenario=str(self.bin / "scenario"))
        self.run_ctx(ctx)
        os.environ["FAKE_SCENARIO"] = scenario_evidence(restore_node="node-c")
        self.run_ctx(ctx, ("submodule_checkpoint",), force=True)
        stages = self.run_ctx(ctx)
        self.assertEqual(stages["docker_desktop_copyback"]["checks"], 2)
        self.assertEqual(stages["docker_desktop_copyback"]["evidence"]["cold_handoff"]["restore_node"], "node-c")

    def test_publication_writes_only_a_run_branch_and_cleans_it_up(self):
        bare = Path(self.git_base.removeprefix("file://")) / "aq-platform/aq-qual-publication.git"
        before = subprocess.check_output(["git", "-C", str(bare), "for-each-ref"])
        self.assertOutcome(self.run_ctx(self.ctx(), ("private_publication",))["private_publication"], "pass", "passed")
        self.assertEqual(subprocess.check_output(["git", "-C", str(bare), "for-each-ref"]), before)


class NegativePaths(Fixture):
    def test_fake_credentials_are_rejected_and_redacted(self):
        token = (self.token_dir / "aq-platform.read").read_text()
        fake_dir = self.case / "fake-tokens"
        shutil.copytree(self.token_dir, fake_dir)
        fake_dir.chmod(0o700)
        (fake_dir / "aq-platform.read").write_text("ghs_" + "f" * 36)
        (fake_dir / "ElectricJack.read").write_text("ghs_" + "e" * 36)
        stages = self.run_ctx(self.ctx(token_dir=fake_dir), ("pinned_logo", "six_pins"))
        for name in ("pinned_logo", "six_pins"):
            self.assertOutcome(stages[name], "fail", "credential_rejected")
        text = self.report_text()
        self.assertNotIn("f" * 36, text)
        self.assertNotIn(token, text)

    def test_missing_token_directory_is_pending(self):
        stages = self.run_ctx(self.ctx(token_dir=None), ("pinned_logo", "six_pins", "private_publication"))
        for stage in stages.values():
            self.assertOutcome(stage, "pending", "missing_credentials", "github_app_token")

    def test_missing_app_installation_is_named(self):
        tokens = self.case / "tokens"
        shutil.copytree(self.token_dir, tokens)
        tokens.chmod(0o700)
        (tokens / "ElectricJack.read").unlink()
        (tokens / "installations.json").write_text(json.dumps({"missing": ["ElectricJack"]}))
        stage = self.run_ctx(self.ctx(token_dir=tokens), ("pinned_logo",))["pinned_logo"]
        self.assertOutcome(stage, "pending", "missing_installation", "github_app_installation:ElectricJack")

    def test_shared_token_directory_is_refused(self):
        tokens = self.case / "tokens"
        shutil.copytree(self.token_dir, tokens)
        tokens.chmod(0o755)
        stage = self.run_ctx(self.ctx(token_dir=tokens), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "pending", "missing_credentials", "github_app_token")

    def test_missing_tools_are_named(self):
        bare = self.case / "nobin"
        bare.mkdir()
        for tool in ("git", "sh", "python3"):
            os.symlink(shutil.which(tool), bare / tool)
        os.environ["PATH"] = str(bare)
        stages = self.run_ctx(self.ctx(), ("pinned_logo", "docker_desktop_copyback"))
        self.assertOutcome(stages["pinned_logo"], "pending", "missing_tool", "git-lfs")
        self.assertOutcome(stages["docker_desktop_copyback"], "pending", "missing_tool", "docker")

    def test_unreachable_docker_daemon(self):
        os.environ["FAKE_DOCKER_OS"] = "down"
        stage = self.run_ctx(self.ctx(), ("docker_desktop_copyback",))["docker_desktop_copyback"]
        self.assertOutcome(stage, "pending", "missing_runtime", "docker_daemon")

    def test_missing_bindings_and_central_lfs(self):
        stages = self.run_ctx(self.ctx(bindings=None), ("six_pins", "private_publication"))
        for stage in stages.values():
            self.assertOutcome(stage, "pending", "missing_bindings")
        stage = self.run_ctx(self.ctx(lfs=None), ("pinned_logo",))["pinned_logo"]
        self.assertOutcome(stage, "pending", "missing_runtime", "central_git_lfs")

    def test_changed_metadata(self):
        bindings = copy.deepcopy(self.bindings)
        bindings["repositories"]["aq-platform/aq-graph"]["id"] = 999
        stage = self.run_ctx(self.ctx(bindings=bindings), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "fail", "metadata_changed")
        self.assertIn("aq-platform/aq-graph: id", stage["detail"])

    def test_missing_grant_is_never_a_pass(self):
        saved = self.fake.repos.pop("aq-platform/aq-worker")
        self.addCleanup(self.fake.repos.__setitem__, "aq-platform/aq-worker", saved)
        stage = self.run_ctx(self.ctx(), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "pending", "missing_grant", "grant:aq-platform/aq-worker")

    def test_stale_pin(self):
        bindings = copy.deepcopy(self.bindings)
        bindings["pins"]["aq-git"]["commit"] = "9" * 40
        stage = self.run_ctx(self.ctx(bindings=bindings), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "fail", "stale_pin")

    def test_wrong_child_file_hash(self):
        bindings = copy.deepcopy(self.bindings)
        bindings["pins"]["aq-server"]["files"]["src/lib.txt"] = "0" * 64
        stage = self.run_ctx(self.ctx(bindings=bindings), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "fail", "wrong_hash")

    def test_declared_url_is_compared_never_fetched(self):
        bindings = copy.deepcopy(self.bindings)
        bindings["pins"]["aq-dashboard"]["repository"] = "aq-platform/aq-graph"
        stage = self.run_ctx(self.ctx(bindings=bindings), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "fail", "metadata_changed")
        self.assertIn("declared URL", stage["detail"])

    def test_changed_pointer_size(self):
        config = copy.deepcopy(self.config)
        config["read_only"]["logo"]["size"] = 150841
        stage = self.run_ctx(self.ctx(config=config), ("pinned_logo",))["pinned_logo"]
        self.assertOutcome(stage, "fail", "pointer_changed")

    def test_corrupt_lfs_object_is_a_wrong_hash(self):
        central = self.case / "central.git"
        shutil.copytree(self.lfs.removeprefix("file://"), central)
        for obj in (central / "lfs" / "objects").rglob("*"):
            if obj.is_file():
                data = bytearray(obj.read_bytes())
                data[0] ^= 0xFF
                obj.write_bytes(bytes(data))
        stage = self.run_ctx(self.ctx(lfs=f"file://{central}"), ("pinned_logo",))["pinned_logo"]
        self.assertOutcome(stage, "fail", "wrong_hash")

    def test_writes_are_refused_outside_disposable_fixtures(self):
        for target, change in (("ElectricJack/moss-and-spade-business-logic", None),
                               ("aq-platform/aq-server", None),
                               ("aq-platform/aq-qual-publication", {"private": False}),
                               ("aq-platform/aq-qual-publication", {"disposable": False})):
            bindings = copy.deepcopy(self.bindings)
            bindings["disposable"]["publication"] = target
            if change:
                bindings["repositories"][target].update(change)
            stage = self.run_ctx(self.ctx(bindings=bindings), ("private_publication",), force=True)["private_publication"]
            self.assertOutcome(stage, "fail", "fixture_not_disposable")
        bindings = copy.deepcopy(self.bindings)
        bindings["repositories"]["aq-platform/aq-not-prefixed"] = {"id": 5, "private": True, "disposable": True}
        bindings["disposable"]["publication"] = "aq-platform/aq-not-prefixed"
        stage = self.run_ctx(self.ctx(bindings=bindings), ("private_publication",), force=True)["private_publication"]
        self.assertOutcome(stage, "fail", "fixture_not_disposable")

    def test_publicised_disposable_fixture_is_changed_metadata(self):
        saved = dict(self.fake.repos["aq-platform/aq-qual-publication"])
        self.fake.repos["aq-platform/aq-qual-publication"]["private"] = False
        self.addCleanup(self.fake.repos.__setitem__, "aq-platform/aq-qual-publication", saved)
        stage = self.run_ctx(self.ctx(), ("private_publication",))["private_publication"]
        self.assertOutcome(stage, "fail", "metadata_changed")

    def test_scenario_evidence_is_validated(self):
        cases = {"missing_scenario": None,
                 "stale_pin": scenario_evidence(restored_child_commit="2" * 40),
                 "wrong_hash": scenario_evidence(restored_files={"child/asset.bin": "b" * 64}),
                 "invalid_evidence": scenario_evidence(restore_node="node-a")}
        for outcome, evidence in cases.items():
            if evidence:
                os.environ["FAKE_SCENARIO"] = evidence
            scenario = str(self.bin / "scenario") if evidence else None
            stage = self.run_ctx(self.ctx(scenario=scenario), ("submodule_checkpoint",), force=True)["submodule_checkpoint"]
            self.assertEqual(stage["outcome"], outcome, stage["detail"])
        os.environ["FAKE_SCENARIO"] = '{"not": "enough"}'
        stage = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")), ("submodule_checkpoint",),
                             force=True)["submodule_checkpoint"]
        self.assertOutcome(stage, "fail", "invalid_evidence")

    def test_scenario_from_another_candidate_is_refused(self):
        os.environ["FAKE_SCENARIO"] = scenario_evidence(candidate={"digest": "sha256:" + "0" * 64, "commit": COMMIT})
        stage = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")), ("submodule_checkpoint",))
        self.assertOutcome(stage["submodule_checkpoint"], "fail", "invalid_evidence")

    def test_a_leaked_secret_refuses_the_whole_report(self):
        token = (self.token_dir / "aq-platform.read").read_text()
        ctx = self.ctx(scenario=str(self.bin / "scenario"))
        ctx.token("aq-platform", "read")
        os.environ["FAKE_SCENARIO"] = scenario_evidence(build_node=token)
        with self.assertRaises(gq.Refused):
            self.run_ctx(ctx, ("submodule_checkpoint",))
        self.assertEqual(self.report_text(), "")

    def test_redaction_of_known_secret_shapes(self):
        ctx = self.ctx()
        text = ctx.redact("Authorization: Bearer abc https://x-access-token:secret@github.com ghp_" + "A" * 36)
        self.assertNotIn("abc", text)
        self.assertNotIn("secret", text)
        self.assertNotIn("A" * 36, text)


class ReportLifecycle(Fixture):
    def test_rerun_is_retry_safe_and_keeps_passes(self):
        first = self.run_ctx(self.ctx(), ("six_pins", "submodule_checkpoint"))
        again = self.run_ctx(self.ctx(), ("six_pins", "submodule_checkpoint"), at=AT + dt.timedelta(minutes=1))
        self.assertEqual(again["six_pins"], first["six_pins"])
        self.assertEqual(again["submodule_checkpoint"]["checks"], 1)

    def test_report_cannot_be_reused_for_another_candidate_or_mode(self):
        self.run_ctx(self.ctx(), ("submodule_checkpoint",))
        path = next(self.reports.glob("*.json"))
        other = self.reports / ("sha256-" + "cd" * 32 + ".json")
        shutil.copy(path, other)
        with self.assertRaises(gq.Refused):
            self.run_ctx(self.ctx(candidate="sha256:" + "cd" * 32), ("submodule_checkpoint",))
        with self.assertRaises(gq.Refused):
            self.run_ctx(self.ctx(mode="fixture"), ("submodule_checkpoint",))
        with self.assertRaises(gq.Refused):
            self.ctx(candidate="main")

    def test_bounded_revisit_and_immediate_recheck_on_new_prerequisite(self):
        stage = self.run_ctx(self.ctx(), ("submodule_checkpoint",))["submodule_checkpoint"]
        self.assertEqual(stage["next_check_at"], gq.iso(AT + dt.timedelta(hours=1)))
        not_yet = self.run_ctx(self.ctx(), ("submodule_checkpoint",), at=AT + dt.timedelta(minutes=30))
        self.assertEqual(not_yet["submodule_checkpoint"]["checks"], 1)
        at = AT
        for checks in range(2, 13):
            at += dt.timedelta(days=2)
            stage = self.run_ctx(self.ctx(), ("submodule_checkpoint",), at=at)["submodule_checkpoint"]
            self.assertEqual(stage["checks"], checks)
        self.assertIsNone(stage["next_check_at"])
        later = self.run_ctx(self.ctx(), ("submodule_checkpoint",), at=at + dt.timedelta(days=30))
        self.assertEqual(later["submodule_checkpoint"]["checks"], 12)
        # The scenario becomes available: the fingerprint changes and the stage is rechecked at once.
        stage = self.run_ctx(self.ctx(scenario=str(self.bin / "scenario")), ("submodule_checkpoint",),
                             at=at + dt.timedelta(days=30))["submodule_checkpoint"]
        self.assertOutcome(stage, "pass", "passed")
        self.assertIsNone(stage["next_check_at"])

    def test_recheck_cli_reruns_due_trusted_reports_only(self):
        self.run_ctx(self.ctx(), ("submodule_checkpoint",), at=AT - dt.timedelta(days=1))
        path = next(self.reports.glob("*.json"))
        bindings = self.case / "bindings.json"
        bindings.write_text(json.dumps(self.bindings))
        config = self.case / "config.json"
        config.write_text(json.dumps(self.config))
        with mock.patch.dict(os.environ, {"AQ_QUAL_CHECKPOINT_SCENARIO": str(self.bin / "scenario")}):
            code = gq.main(["recheck", "--report-dir", str(self.reports), "--bindings", str(bindings),
                            "--config", str(config),
                            "--token-dir", str(self.token_dir), "--git-base", self.git_base,
                            "--api-base", self.fake.url])
        self.assertEqual(code, 0)
        stages = json.loads(path.read_text())["stages"]
        self.assertOutcome(stages["submodule_checkpoint"], "pass", "passed")
        self.assertOutcome(stages["six_pins"], "pass", "passed")
        fixture = self.reports / ("sha256-" + "ee" * 32 + ".json")
        fixture.write_text(json.dumps({"schema": gq.SCHEMA, "mode": "fixture", "stages": {},
                                       "candidate": {"digest": "sha256:" + "ee" * 32, "commit": COMMIT}}))
        before = fixture.read_text()
        gq.main(["recheck", "--report-dir", str(self.reports), "--config", str(config)])
        self.assertEqual(fixture.read_text(), before)

    def test_unserved_commit_is_distinct(self):
        config = copy.deepcopy(self.config)
        config["read_only"]["parent"]["commit"] = "9" * 40
        stage = self.run_ctx(self.ctx(config=config), ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "fail", "commit_unavailable")

    def test_preflight_names_missing_prerequisites_without_network(self):
        calls = len(self.fake.calls)
        result = gq.preflight(self.ctx(bindings=None, token_dir=None, lfs=None))
        self.assertEqual(len(self.fake.calls), calls)
        missing = {m["prerequisite"] for m in result["pinned_logo"]["missing"]}
        self.assertEqual(missing, {"approved_bindings", "github_app_token", "central_git_lfs"})
        self.assertFalse(result["docker_desktop_copyback"]["ready"])
        os.environ["FAKE_DOCKER_OS"] = "Docker Desktop"
        self.assertFalse(gq.preflight(self.ctx())["docker_desktop_copyback"]["ready"])
        self.assertTrue(gq.preflight(self.ctx(scenario=str(self.bin / "scenario")))["docker_desktop_copyback"]["ready"])


class TokenMinting(Fixture):
    def test_partial_installation_does_not_block_other_stages_and_rechecks_when_restored(self):
        self.fake.denied_grants.add("aq-qual-publication")
        self.addCleanup(self.fake.denied_grants.clear)
        key = self.case / "app.pem"
        subprocess.run(["openssl", "genrsa", "-out", str(key), "2048"], check=True, stderr=subprocess.DEVNULL)
        key.chmod(0o600)
        partial = self.case / "partial"
        minted, _ = gq.mint_tokens(42, str(key), partial, self.config, self.bindings, self.fake.url)
        self.assertIn("aq-platform.write.aq-qual-parent", minted)
        self.assertNotIn("aq-platform.write", minted)
        scenario = str(self.bin / "scenario")
        stages = self.run_ctx(self.ctx(token_dir=partial, scenario=scenario))
        self.assertOutcome(stages["private_publication"], "pending", "missing_grant",
                           "grant:aq-platform/aq-qual-publication")
        self.assertOutcome(stages["six_pins"], "pass", "passed")
        self.assertOutcome(stages["submodule_checkpoint"], "pass", "passed")
        self.fake.denied_grants.clear()
        restored = self.case / "restored"
        gq.mint_tokens(42, str(key), restored, self.config, self.bindings, self.fake.url)
        stages = self.run_ctx(self.ctx(token_dir=restored, scenario=scenario), at=AT + dt.timedelta(minutes=1))
        self.assertOutcome(stages["private_publication"], "pass", "passed")
        self.assertEqual(stages["private_publication"]["checks"], 2)
        self.assertEqual(stages["submodule_checkpoint"]["checks"], 1)

    def test_tokens_are_scoped_private_and_installations_reported(self):
        key = self.case / "app.pem"
        subprocess.run(["openssl", "genrsa", "-out", str(key), "2048"], check=True, stderr=subprocess.DEVNULL)
        key.chmod(0o600)
        bindings = copy.deepcopy(self.bindings)
        bindings["repositories"]["other-owner/aq-qual-x"] = {"id": 7, "private": True, "disposable": True}
        bindings["disposable"]["submodule_child"] = "other-owner/aq-qual-x"
        bindings["disposable"]["read_only_repository"] = self.config["read_only"]["logo"]["repository"]
        bindings["disposable"]["unapproved_repository"] = "aq-platform/aq-qual-public"
        bindings["repositories"]["aq-platform/aq-qual-public"] = {"id": 8, "private": False, "disposable": True}
        tokens = self.case / "minted"
        start = len(self.fake.calls)
        minted, missing = gq.mint_tokens(42, str(key), tokens, self.config, bindings, self.fake.url)
        self.assertEqual(sorted(minted), ["ElectricJack.read", "aq-platform.read", "aq-platform.write"])
        self.assertEqual(missing, ["other-owner"])
        self.assertEqual(tokens.stat().st_mode & 0o777, 0o700)
        self.assertTrue(all((tokens / m).stat().st_mode & 0o777 == 0o600 for m in minted))
        posts = {c[1]: c[2] for c in self.fake.calls[start:] if c[0] == "POST"}
        bodies = list(posts.values())
        write = [b for b in bodies if b["permissions"]["contents"] == "write"]
        self.assertEqual(write, [{"repositories": ["aq-qual-parent", "aq-qual-publication"],
                                  "permissions": {"contents": "write", "metadata": "read"}}])
        read_repos = sorted(r for b in bodies if b["permissions"]["contents"] == "read" for r in b["repositories"])
        self.assertNotIn("aq-qual-publication", read_repos)
        self.assertIn("moss-and-spade-business-logic", read_repos)
        jwt = next(c[2] for c in self.fake.calls[start:] if c[0] == "GET")
        self.assertRegex(jwt, r"^Bearer [\w-]+\.[\w-]+\.[\w-]+$")
        ctx = self.ctx(token_dir=tokens, bindings=bindings)
        stage = self.run_ctx(ctx, ("six_pins",))["six_pins"]
        self.assertOutcome(stage, "pass", "passed")

    def test_shared_key_file_is_refused(self):
        key = self.case / "app.pem"
        key.write_text("not a key")
        key.chmod(0o644)
        with self.assertRaises(gq.Refused):
            gq.app_jwt(1, str(key))


if __name__ == "__main__":
    unittest.main(verbosity=2 if "-v" in sys.argv else 1)
