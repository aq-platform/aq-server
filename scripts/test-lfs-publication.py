#!/usr/bin/env python3
"""Local tests of the disposable GitHub used by the LFS publication scenario.

Official Git and Git LFS clients talk to it over verified TLS. These are
fixture results: they never stand for a worker, server or image outcome.
"""
import argparse
import base64
import hashlib
import json
from pathlib import Path
import os
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.request

import handoff_stack as stack
import lfs_custody_fixture as asset
import lfs_forge

custody = stack.load("test_lfs_custody", "test-lfs-custody.py")
driver = stack.load("lfs_publication_smoke", "lfs-publication-smoke.py")
TOKEN = "synthetic-forge-token"
FIRST, SECOND = asset.versions()


class StepTests(unittest.TestCase):
    """The in-sandbox agent, driven through its step file."""

    def run_steps(self, work, steps):
        reports, step = [], work.parent / "step.json"

        def observe(phase, **fields):
            reports.append(fields)
            if steps:
                step.write_text(json.dumps({"step": len(reports), **steps.pop(0)}))
        done = asset.publication(work, lambda message: hashlib.sha1(message.encode()).hexdigest(), observe,
                                 lambda text: text, step)
        return done, reports

    def test_steps_build_edit_revert_and_conclude_with_exact_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory) / "work"
            (work / "design").mkdir(parents=True)
            (work / asset.PATH).write_bytes(FIRST)
            done, reports = self.run_steps(work, [
                {"build": True, "files": {"src/a.txt": "a"}, "message": "code"}, {"revision": 2, "message": "edit"},
                {"revision": 1, "message": "revert"}, {"conclude": "done"}])
            self.assertEqual(done, "done")
            self.assertEqual([r["asset"] for r in reports], [asset.facts(d) for d in (FIRST, FIRST, SECOND, FIRST, FIRST)])
            self.assertEqual(len(set(reports[-1]["commits"])), 3)
            self.assertEqual((work / asset.BUILD).read_text(), "{sha256} {size}\n".format(**asset.facts(FIRST)))

    def test_a_pointer_left_in_the_workspace_cannot_build(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory) / "work"
            (work / "design").mkdir(parents=True)
            (work / asset.PATH).write_bytes(asset.pointer(FIRST))
            with self.assertRaisesRegex(RuntimeError, "pointer"):
                self.run_steps(work, [{"build": True, "message": "code"}])
            self.assertFalse((work / asset.BUILD).exists())


class ConflictingReturnTests(unittest.TestCase):
    """What the driver does while the server cannot launch a conflicting return."""

    def test_publication_tasks_use_the_default_workspace(self):
        backend = driver.stack.ImageBackend()
        backend.mutate = lambda *args, workspace: self.assertIsNone(workspace)
        task = backend.task(None, "Publish the brand asset")
        self.assertIsNone(backend.task_workspaces[task])
        self.assertIsNone(backend.task_projects[task])

    def test_slot_numbers_are_local_to_the_registered_node(self):
        slot = driver.slot_identity
        first = {"node": "node-one", "slot": 2, "attempt_id": "a"}
        self.assertNotEqual(slot(first), slot(dict(first, node="node-two")))
        self.assertNotEqual(slot(first), slot(dict(first, slot=1)))
        self.assertEqual(slot(first), slot(dict(first, attempt_id="b")))

    def test_a_task_the_server_gave_up_on_fails_at_once(self):
        backend = driver.ImageBackend()
        backend.rows = lambda *_, **__: []
        backend.admission = lambda _: [200, {"data": {"admission": {"reason": {"decision": driver.GAVE_UP}}}}]
        with self.assertRaisesRegex(AssertionError, driver.GAVE_UP):
            backend.running("task", {"name": "worker-two", "node_ids": []})

    def test_a_conflict_the_first_case_never_reached_is_a_failure(self):
        context = driver.hs.Context(driver.CASES[1], driver.ImageBackend())
        with self.assertRaisesRegex(AssertionError, "reached its conflicting return"):
            driver.conflicting_return(context)
        self.assertTrue(all(case.required for case in driver.CASES))


class ForgeTests(unittest.TestCase):
    def test_forge_is_in_the_compose_stack_before_startup(self):
        from unittest.mock import patch
        backend = driver.ImageBackend()
        with tempfile.TemporaryDirectory() as directory:
            backend.work = Path(directory)
            parent = type(backend).__bases__[0]
            with patch.object(parent, "start_stack") as start:
                backend.start_stack()
                start.assert_called_once()
            backend.compose_overrides.append(backend.work / "logging.yml")
            self.assertIn(backend.work / "compose.lfs-forge.yaml", backend.compose_overrides)

    git_lfs = None

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=127.0.0.1",
                        "-addext", "subjectAltName=IP:127.0.0.1", "-keyout", self.root / "key.pem", "-out",
                        self.root / "cert.pem"], check=True, capture_output=True)
        (self.root / "forge").mkdir()
        self.forge = lfs_forge.Forge(self.root / "forge", "git", "fixture", "assets", TOKEN)
        self.web = self.serve(lfs_forge.Web, (self.root / "cert.pem", self.root / "key.pem"))
        self.forge.host = f"127.0.0.1:{self.web}"
        self.url = f"https://{self.forge.host}/fixture/assets.git"
        self.api = self.serve(lfs_forge.Api)
        self.forge.advance("README.md", b"base\n", "base")
        self.forge.advance("design/.gitattributes", asset.ATTRIBUTES.encode(), "track assets")

    def serve(self, kind, tls=None):
        found = lfs_forge.server(kind, self.forge, ("127.0.0.1", 0), tls)
        self.addCleanup(found.server_close)
        self.addCleanup(found.shutdown)
        return found.server_port

    def client(self, *args, cwd=None, token=TOKEN, check=True):
        header = "Authorization: Basic " + base64.b64encode(f"x-access-token:{token}".encode()).decode()
        config = {f"http.{self.url}.extraHeader": header, "http.sslCAInfo": str(self.root / "cert.pem"),
                  "filter.lfs.process": f"{self.git_lfs} filter-process", "filter.lfs.required": "true",
                  "filter.lfs.clean": f"{self.git_lfs} clean -- %f", "filter.lfs.smudge": f"{self.git_lfs} smudge -- %f",
                  "user.name": "Client", "user.email": "client@invalid", "lfs.locksverify": "false",
                  "lfs.transfer.maxretries": "1", "alias.lfs": f"!{self.git_lfs}"}
        env = {"PATH": f"{self.git_lfs.parent}:{os.environ['PATH']}", "HOME": str(self.root), "GIT_CONFIG_NOSYSTEM": "1",
               "GIT_CONFIG_GLOBAL": os.devnull, "GIT_TERMINAL_PROMPT": "0", "GIT_CONFIG_COUNT": str(len(config))}
        for index, (key, value) in enumerate(config.items()):
            env |= {f"GIT_CONFIG_KEY_{index}": key, f"GIT_CONFIG_VALUE_{index}": value}
        return subprocess.run(["git", *map(str, args)], cwd=cwd, env=env, check=check, capture_output=True, timeout=60)

    def clone(self, name, *args, **kwargs):
        done = self.client("clone", "--quiet", *args, self.url, self.root / name, **kwargs)
        return self.root / name if done.returncode == 0 else done

    def branch(self, name, contents):
        """A task branch with one commit per content, published LFS objects first."""
        work = self.clone("work-" + name)
        self.client("switch", "--quiet", "-c", name, cwd=work)
        for content in contents:
            (work / asset.PATH).write_bytes(content)
            self.client("add", "-A", cwd=work)
            self.client("commit", "--quiet", "-m", hashlib.sha256(content).hexdigest(), cwd=work)
        return work, self.client("rev-parse", "HEAD", cwd=work).stdout.decode().strip()

    def publish(self, work, name, check=True):
        uploaded = self.client("lfs", "push", "origin", name, cwd=work, check=check)
        return uploaded if uploaded.returncode else self.client("push", "--quiet", "origin", name, cwd=work, check=check)

    def call(self, method, path, body=None, token=TOKEN):
        request = urllib.request.Request(f"http://127.0.0.1:{self.api}{path}", method=method,
                                         data=None if body is None else json.dumps(body).encode(),
                                         headers={"Authorization": f"token {token}"})
        try:
            with urllib.request.urlopen(request, timeout=30) as answer:
                raw = answer.read()
                return answer.status, json.loads(raw) if raw else None
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read())

    def open(self, head):
        return self.call("POST", "/repos/fixture/assets/pulls", {"head": head, "base": "main", "title": "Asset"})

    def merge(self, number, sha):
        return self.call("PUT", f"/repos/fixture/assets/pulls/{number}/merge", {"sha": sha, "merge_method": "merge"})

    def kinds(self):
        return [event["event"] for event in self.forge.events]

    def test_a_reverted_asset_is_published_reviewed_merged_and_downloaded_fresh(self):
        work, head = self.branch("aq/task", (FIRST, SECOND, FIRST))
        self.publish(work, "aq/task")
        for data in (FIRST, SECOND):
            self.assertEqual((self.forge.assets / asset.facts(data)["sha256"]).read_bytes(), data)
        self.assertEqual((self.clone("review", "--branch", "aq/task") / asset.PATH).read_bytes(), FIRST)
        status, pull = self.open("aq/task")
        self.assertEqual((status, pull["head"]["sha"], pull["mergeable_state"]), (201, head, "blocked"))
        self.assertEqual(self.open("aq/task")[0], 422)
        self.assertEqual(self.merge(1, head)[0], 405)
        self.forge.checks[head] = "success"
        self.assertEqual(self.merge(1, "0" * 40)[0], 409)
        status, merged = self.merge(1, head)
        self.assertEqual((status, merged["merged"]), (200, True))
        self.assertEqual(self.merge(1, head)[0], 405)
        fresh = self.clone("fresh")
        self.assertEqual((fresh / asset.PATH).read_bytes(), FIRST)
        self.assertEqual(self.client("show", f"HEAD:{asset.PATH}", cwd=fresh).stdout, asset.pointer(FIRST))
        parents = self.call("GET", f"/repos/fixture/assets/git/commits/{merged['sha']}")[1]["parents"]
        self.assertEqual(parents[1]["sha"], head)

    def test_wrong_credentials_and_a_push_to_main_are_refused(self):
        self.assertNotEqual(self.clone("denied", token="wrong", check=False).returncode, 0)
        self.assertEqual(self.call("GET", "/repos/fixture/assets/pulls", token="wrong")[0], 401)
        self.assertEqual(self.call("GET", "/repos/fixture/other")[0], 404)
        work = self.clone("work")
        before = self.forge.tip("main")
        self.client("commit", "--quiet", "--allow-empty", "-m", "direct", cwd=work)
        self.assertNotEqual(self.client("push", "--quiet", "origin", "main", cwd=work, check=False).returncode, 0)
        self.assertEqual(self.forge.tip("main"), before)

    def test_object_actions_need_their_own_signature_and_refuse_the_repository_credential(self):
        oid = asset.facts(FIRST)["sha256"]
        (self.forge.assets / oid).write_bytes(FIRST)
        signed = self.forge.action("download", oid)["href"]
        context = lfs_forge.ssl.create_default_context(cafile=str(self.root / "cert.pem"))

        def get(url, headers={}):
            try:
                return urllib.request.urlopen(urllib.request.Request(url, headers=headers), context=context).status
            except urllib.error.HTTPError as error:
                return error.code
        self.assertEqual(get(signed), 200)
        self.assertEqual(get(signed, {"Authorization": "Basic x"}), 403)
        self.assertEqual(get(signed.replace("op=download", "op=upload")), 403)
        self.assertEqual(get(signed.split("?")[0]), 403)

    def test_upload_and_download_faults_leave_the_branch_absent_and_recover(self):
        work, head = self.branch("aq/task", (FIRST,))
        for fault, event in (("upload-denied", "lfs_upload_denied"), ("upload-interrupt", "lfs_upload_interrupted")):
            with self.subTest(fault=fault):
                self.forge.mode = fault
                self.assertNotEqual(self.publish(work, "aq/task", check=False).returncode, 0)
                self.assertIn(event, self.kinds())
                self.assertIsNone(self.forge.tip("aq/task"))
                self.assertEqual(self.forge.control("/", {})["assets"], {})
        self.forge.mode = "available"
        self.publish(work, "aq/task")
        self.assertEqual(self.forge.tip("aq/task"), head)
        for fault in ("missing", "corrupt"):
            with self.subTest(fault=fault):
                self.forge.mode = fault
                self.assertNotEqual(self.clone("faulty-" + fault, "--branch", "aq/task", check=False).returncode, 0)

    def test_a_lost_push_reply_leaves_one_applied_update(self):
        work, head = self.branch("aq/task", (FIRST,))
        self.forge.mode = "push-reply-lost"
        self.assertNotEqual(self.publish(work, "aq/task", check=False).returncode, 0)
        self.assertEqual(self.forge.tip("aq/task"), head)
        self.publish(work, "aq/task")
        self.assertEqual(self.kinds().count("branch_pushed"), 1)

    def test_a_failed_check_lists_one_failed_run_and_a_rerun_changes_nothing(self):
        sha = self.forge.tip("main")
        runs = f"/repos/fixture/assets/actions/runs?head_sha={sha}"
        self.assertEqual(self.call("GET", runs)[1]["workflow_runs"], [])
        self.forge.checks[sha] = "failure"
        found = self.call("GET", runs)[1]["workflow_runs"]
        self.assertEqual([(r["head_sha"], r["conclusion"]) for r in found], [(sha, "failure")])
        self.assertEqual(self.call("POST", f"/repos/fixture/assets/actions/runs/{found[0]['id']}/rerun-failed-jobs")[0], 201)
        self.assertEqual(self.call("GET", f"/repos/fixture/assets/commits/{sha}/check-runs")[1]["check_runs"][0]["conclusion"],
                         "failure")

    def test_independent_edits_merge_and_competing_asset_edits_conflict(self):
        work, head = self.branch("aq/task", (FIRST,))
        self.publish(work, "aq/task")
        self.open("aq/task")
        self.forge.checks[head] = "success"
        self.forge.advance("docs/guide.md", b"independent\n", "independent edit")
        self.assertTrue(self.forge.pull(1)["mergeable"])
        self.forge.advance(asset.PATH, SECOND, "competing asset edit")
        self.assertEqual(self.client("show", f"HEAD:{asset.PATH}", cwd=self.clone("main")).stdout, asset.pointer(SECOND))
        self.assertEqual(self.forge.pull(1)["mergeable_state"], "dirty")
        self.assertEqual(self.merge(1, head)[0], 405)
        self.assertEqual({p.name for p in self.forge.assets.iterdir()}, {asset.facts(d)["sha256"] for d in (FIRST, SECOND)})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--git-lfs", type=Path)
    group.add_argument("--download-lfs", action="store_true")
    arguments = parser.parse_args()
    with custody.selected_lfs(arguments) as binary:
        ForgeTests.git_lfs = Path(binary).absolute()
        result = unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__]))
    sys.exit(0 if result.wasSuccessful() and result.testsRun and not result.skipped else 1)
