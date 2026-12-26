#!/usr/bin/env python3
"""Local tests of the L11 LFS delivery remote, driver and negative paths.

Without a Git LFS binary these use plain Git only. --git-lfs PATH or
--download-lfs (the manifest-pinned public archive, to a temporary directory)
also runs every scenario case with the official clients and checks the
evidence. These are fixture results, never native-worker or image results.
"""
import argparse
import base64
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request

import handoff_scenarios as hs
import lfs_custody_fixture as asset
import lfs_delivery_remote as remote_fixture


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


scenario = load("lfs_delivery_scenario", "lfs-delivery-scenario.py")
custody_tests = load("test_lfs_custody", "test-lfs-custody.py")
GIT_IDENTITY = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@invalid", "GIT_COMMITTER_NAME": "t",
                "GIT_COMMITTER_EMAIL": "t@invalid"}


class RemoteCase(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="lfs-delivery-test-")
        self.root = Path(self.directory.name)
        self.remote = remote_fixture.Remote(self.root / "remote")
        self.remote.create("proj")
        self.remote.create("other")
        self.writer = self.remote.grant("writer", write=["proj"])
        self.reader = self.remote.grant("reader", read=["proj"])
        self.remote.start()

    def tearDown(self):
        self.remote.stop()
        self.directory.cleanup()

    def request(self, path, body=None, grant=None, method=None, headers=None):
        request = urllib.request.Request(f"http://127.0.0.1:{self.remote.port}{path}", body, method=method,
                                         headers={**({"Authorization": grant.header().split(": ", 1)[1]}
                                                     if grant else {}), **(headers or {})})
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    def batch(self, operation, objects, grant, repo="proj"):
        status, body = self.request(f"/{repo}.git/info/lfs/objects/batch", json.dumps(
            {"operation": operation, "objects": objects}).encode(), grant,
            headers={"Content-Type": remote_fixture.LFS_JSON})
        return status, json.loads(body) if body else None

    def git(self, cwd, *args, grant=None, check=True):
        config = {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "http.extraHeader",
                  "GIT_CONFIG_VALUE_0": grant.header()} if grant else {}
        result = subprocess.run(["git", *args], cwd=cwd, capture_output=True,
                                env=remote_fixture.clean_env({**GIT_IDENTITY, **config}))
        if check and result.returncode:
            self.fail(f"git {args[0]}: {result.stderr.decode()[-400:]}")
        return result

    def seeded(self, name="seed"):
        checkout = self.root / name
        checkout.mkdir()
        self.git(checkout, "init", "--quiet", "--initial-branch=main")
        (checkout / "a.txt").write_text(name)
        self.git(checkout, "add", ".")
        self.git(checkout, "commit", "--quiet", "-m", name)
        self.git(checkout, "remote", "add", "origin", self.remote.url("proj"))
        return checkout


class RemoteTests(RemoteCase):
    def test_every_route_requires_a_scoped_grant(self):
        self.assertEqual(self.request("/proj.git/info/refs?service=git-upload-pack")[0], 401)
        forged = remote_fixture.Grant(self.remote, "forged", "not-issued")
        self.assertEqual(self.request("/proj.git/info/refs?service=git-upload-pack", grant=forged)[0], 401)
        self.assertEqual(self.request("/other.git/info/refs?service=git-upload-pack", grant=self.writer)[0], 403)
        self.assertEqual(self.request("/proj.git/info/refs?service=git-receive-pack", grant=self.reader)[0], 403)
        self.assertEqual(self.request("/proj.git/info/refs?service=git-upload-pack", grant=self.reader)[0], 200)
        self.assertEqual(self.batch("upload", [], self.reader)[0], 403)
        self.assertEqual(self.request("/proj.git/HEAD", grant=self.reader)[0], 404, "no dumb HTTP")
        self.assertEqual(self.request("/missing.git/info/refs", grant=self.reader)[0], 404)

    def test_revocation_applies_to_the_next_request_and_restores(self):
        self.remote.revoke(self.reader)
        self.assertEqual(self.batch("download", [], self.reader)[0], 403)
        self.remote.restore(self.reader)
        self.assertEqual(self.batch("download", [], self.reader)[0], 200)
        events = [event["event"] for event in self.remote.snapshot()["events"]]
        self.assertIn("grant_revoked", events)
        self.assertIn("denied", events)

    def test_objects_upload_verified_and_download_with_faults(self):
        data = b"object bytes"
        oid = hashlib.sha256(data).hexdigest()
        status, reply = self.batch("upload", [{"oid": oid, "size": len(data)}], self.writer)
        self.assertEqual(status, 200)
        href = reply["objects"][0]["actions"]["upload"]["href"]
        path = href.split(str(self.remote.port), 1)[1]
        self.assertEqual(self.request(path, b"other bytes!", self.writer, "PUT")[0], 422, "digest checked")
        self.assertFalse(self.remote.stored("proj", oid))
        self.assertEqual(self.request(path, data, self.reader, "PUT")[0], 403, "upload needs write")
        self.assertEqual(self.request(path, data, self.writer, "PUT")[0], 200)
        self.assertEqual(self.remote.transfers("uploads", "proj", oid), 1)
        _, again = self.batch("upload", [{"oid": oid, "size": len(data)}], self.writer)
        self.assertNotIn("actions", again["objects"][0], "a stored object needs no second upload")
        _, reply = self.batch("download", [{"oid": oid, "size": len(data)}], self.reader)
        self.assertEqual(self.request(path, grant=self.reader)[1], data)
        self.assertEqual(self.remote.transfers("downloads", "proj", oid), 1)
        self.remote.fault(corrupt={oid})
        corrupt = self.request(path, grant=self.reader)[1]
        self.assertNotEqual(hashlib.sha256(corrupt).hexdigest(), oid)
        self.remote.fault(corrupt=set(), missing={oid})
        _, reply = self.batch("download", [{"oid": oid, "size": len(data)}], self.reader)
        self.assertEqual(reply["objects"][0]["error"]["code"], 404)
        self.assertEqual(self.request(path, grant=self.reader)[0], 404)
        self.remote.fault(missing=set())
        _, reply = self.batch("download", [{"oid": oid, "size": len(data) + 1}], self.reader)
        self.assertEqual(reply["objects"][0]["error"]["code"], 422, "size must match")
        _, reply = self.batch("download", [{"oid": "x" * 64, "size": 1}], self.reader)
        self.assertEqual(reply["objects"][0]["error"]["code"], 422)
        with self.assertRaises(KeyError):
            self.remote.fault(unknown=1)

    def test_interrupted_upload_stores_nothing(self):
        data = bytes(range(256)) * 64
        oid = hashlib.sha256(data).hexdigest()
        self.remote.fault(interrupt_uploads=1)
        with self.assertRaises((ConnectionError, urllib.error.URLError, OSError)):
            self.request(f"/proj.git/info/lfs/objects/{oid}", data, self.writer, "PUT")
        self.assertFalse(self.remote.stored("proj", oid))
        self.assertEqual(self.remote.transfers("interrupted_uploads", "proj", oid), 1)
        self.assertEqual(self.request(f"/proj.git/info/lfs/objects/{oid}", data, self.writer, "PUT")[0], 200)

    def test_lost_push_reply_after_the_ref_update_records_one_transition(self):
        checkout = self.seeded()
        head = self.git(checkout, "rev-parse", "HEAD").stdout.decode().strip()
        self.remote.fault(lose_push_replies=1)
        lost = self.git(checkout, "push", "origin", "HEAD:main", grant=self.writer, check=False)
        self.assertNotEqual(lost.returncode, 0, "the client never sees the reply")
        self.assertEqual(self.remote.head("proj", "refs/heads/main"), head, "the remote applied the update")
        self.assertEqual(self.remote.ref_transitions("proj", "refs/heads/main"),
                         [{"repository": "proj", "ref": "refs/heads/main", "old": None, "new": head}])
        replay = self.git(checkout, "push", "origin", "HEAD:main", grant=self.writer)
        self.assertEqual(replay.returncode, 0)
        self.assertEqual(len(self.remote.ref_transitions("proj")), 1, "an up-to-date replay moves nothing")
        self.assertEqual(self.git(checkout, "push", "origin", "HEAD:main", grant=self.reader,
                                  check=False).returncode != 0, True)

    def test_offline_refuses_connections_and_restart_keeps_state(self):
        checkout = self.seeded()
        self.git(checkout, "push", "origin", "HEAD:main", grant=self.writer)
        port = self.remote.port
        self.remote.stop()
        self.assertFalse(self.remote.online)
        self.assertNotEqual(self.git(checkout, "ls-remote", "origin", grant=self.reader, check=False).returncode, 0)
        self.remote.start()
        self.assertEqual(self.remote.port, port)
        self.assertIn(b"refs/heads/main", self.git(checkout, "ls-remote", "origin", grant=self.reader).stdout)

    def test_standalone_sidecar_writes_a_private_ready_file(self):
        ready = self.root / "ready.json"
        process = subprocess.Popen([sys.executable, str(Path(__file__).with_name("lfs_delivery_remote.py")),
                                    "--root", str(self.root / "sidecar"), "--repository", "proj",
                                    "--ready-file", str(ready)])
        try:
            deadline = time.monotonic() + 30
            while not (ready.exists() and ready.stat().st_size):
                self.assertIsNone(process.poll(), "sidecar exited before it was ready")
                self.assertLess(time.monotonic(), deadline, "sidecar never became ready")
                time.sleep(0.02)
            self.assertEqual(ready.stat().st_mode & 0o777, 0o600)
            found = json.loads(ready.read_text())
            header = base64.b64encode(f"fixture:{found['credential']}".encode()).decode()
            request = urllib.request.Request(f"http://127.0.0.1:{found['port']}/proj.git/info/refs"
                                             "?service=git-receive-pack", headers={"Authorization": "Basic " + header})
            with urllib.request.urlopen(request, timeout=30) as response:
                self.assertEqual(response.status, 200)
        finally:
            process.terminate()
            process.wait()


class FakeClient:
    """Enough of scenario.Client for the gate and journal: real files, scripted Git."""

    def __init__(self, root, unmerged="", remote_heads=(), push_code=0):
        self.name = "fake"
        self.checkout = Path(root)
        self.unmerged = unmerged
        self.remote_heads = list(remote_heads)
        self.push_code = push_code
        self.pushes = []
        self.builds = []
        self.backend = self

    def git(self, *args, check=True, **_):
        if args[0] == "ls-files":
            return self.unmerged
        if args[0] == "ls-remote":
            head = self.remote_heads.pop(0)
            return subprocess.CompletedProcess(args, 128 if head == "unreadable" else 0,
                                               ((head or "") + "\t" + args[2] + "\n" if head and head != "unreadable"
                                                else "").encode(), b"")
        if args[0] == "push":
            self.pushes.append(args)
            return subprocess.CompletedProcess(args, self.push_code, b"", b"refused")
        raise AssertionError(args)

    def run(self, argv, **_):
        self.builds.append(argv)
        (self.checkout / scenario.BUILD_OUTPUT).parent.mkdir(exist_ok=True)
        data = (self.checkout / asset.PATH).read_bytes()
        (self.checkout / scenario.BUILD_OUTPUT).write_text(json.dumps(asset.facts(data)))


class GateTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.root = Path(self.directory.name)
        (self.root / "design").mkdir()
        self.data = asset.versions()[0]
        self.found = {"entries": [{"path": asset.PATH, "mode": "100644", "blob": "0" * 40,
                                   **asset.facts(self.data)}]}

    def tearDown(self):
        self.directory.cleanup()

    def test_a_pointer_checkout_cannot_start_a_build(self):
        (self.root / asset.PATH).write_bytes(asset.pointer(self.data))
        client = FakeClient(self.root)
        with self.assertRaisesRegex(scenario.BuildRefused, "pointer"):
            scenario.sandbox_build(client, self.found)
        self.assertEqual(client.builds, [])

    def test_missing_wrong_or_unmerged_bytes_cannot_build(self):
        client = FakeClient(self.root)
        with self.assertRaises(scenario.BuildRefused):
            scenario.sandbox_build(client, self.found)
        (self.root / asset.PATH).write_bytes(self.data + b"x")
        with self.assertRaisesRegex(scenario.BuildRefused, "differ"):
            scenario.sandbox_build(client, self.found)
        (self.root / asset.PATH).write_bytes(self.data)
        with self.assertRaisesRegex(scenario.BuildRefused, "unresolved"):
            scenario.sandbox_build(FakeClient(self.root, unmerged="100644 abc 2\tdesign/brand logo.bin"), self.found)
        self.assertEqual(client.builds, [])

    def test_exact_bytes_build(self):
        (self.root / asset.PATH).write_bytes(self.data)
        client = FakeClient(self.root)
        self.assertEqual(scenario.sandbox_build(client, self.found), asset.facts(self.data))
        self.assertEqual(len(client.builds), 1)


class PublicationTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.journal = Path(self.directory.name) / "journal.json"

    def tearDown(self):
        self.directory.cleanup()

    def test_success_settles_once_and_replays(self):
        client = FakeClient(self.directory.name)
        entry = scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/aq/t", None)
        self.assertEqual((entry["state"], entry["settlements"], entry["outcomes"]), ("settled", 1, ["pushed"]))
        self.assertEqual(client.pushes[0][2], "--force-with-lease=refs/heads/aq/t:", "lease on an absent ref")
        replay = scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/aq/t", None)
        self.assertEqual(replay["settlements"], 1)
        self.assertEqual(len(client.pushes), 1)
        with self.assertRaisesRegex(scenario.PublicationRefused, "different publication"):
            scenario.Publication(self.journal).publish(client, "op", "d" * 40, "refs/heads/aq/t", None)

    def test_unknown_outcome_waits_for_remote_evidence_then_reconciles_without_pushing(self):
        client = FakeClient(self.directory.name, remote_heads=["unreadable", "unreadable", "c" * 40], push_code=1)
        for _ in range(2):
            with self.assertRaises(scenario.PublicationRefused):
                scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/aq/t", "b" * 40)
        self.assertEqual(len(client.pushes), 1, "no second dispatch without evidence")
        entry = scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/aq/t", "b" * 40)
        self.assertEqual(entry["outcomes"][-1], "reconciled_from_remote")
        self.assertEqual((entry["settlements"], entry["dispatches"], len(client.pushes)), (1, 1, 1))

    def test_a_moved_destination_needs_re_evaluation(self):
        client = FakeClient(self.directory.name, remote_heads=["unreadable", "e" * 40], push_code=1)
        with self.assertRaises(scenario.PublicationRefused):
            scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/main", "b" * 40)
        with self.assertRaisesRegex(scenario.PublicationRefused, "re-evaluation"):
            scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/main", "b" * 40)
        self.assertEqual(len(client.pushes), 1)

    def test_a_provable_refusal_may_dispatch_again(self):
        client = FakeClient(self.directory.name, remote_heads=["b" * 40], push_code=1)
        with self.assertRaises(scenario.PublicationRefused):
            scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/main", "b" * 40)
        state = json.loads(self.journal.read_text())["operations"]["op"]
        self.assertEqual((state["state"], state["outcomes"]), ("intent", ["refused"]))
        client.push_code = 0
        entry = scenario.Publication(self.journal).publish(client, "op", "c" * 40, "refs/heads/main", "b" * 40)
        self.assertEqual((entry["dispatches"], entry["settlements"]), (2, 1))


class InventoryTests(RemoteCase):
    def test_inventory_reads_git_objects_not_the_worktree(self):
        checkout = self.seeded("inventory")
        (checkout / "design").mkdir()
        (checkout / scenario.ATTRIBUTES_PATH).write_text(asset.ATTRIBUTES)
        # Without a configured filter Git stores the bytes as given: the canonical pointer.
        (checkout / asset.PATH).write_bytes(asset.pointer(asset.versions()[0]))
        (checkout / "design/not-tracked.txt").write_text("plain\n")
        self.git(checkout, "add", ".")
        self.git(checkout, "commit", "--quiet", "-m", "pointer")
        backend = scenario.ClientBackend(lfs=sys.executable)
        backend.work = self.root

        class Local(scenario.Client):
            def env(self, extra=None, **_):
                return remote_fixture.clean_env({**GIT_IDENTITY, **(extra or {})})
        client = Local.__new__(Local)
        client.backend, client.name, client.checkout = backend, "inventory", checkout
        (checkout / asset.PATH).write_bytes(b"worktree edit is ignored")
        found = scenario.inventory(client)
        blob = self.git(checkout, "rev-parse", f"HEAD:{asset.PATH}").stdout.decode().strip()
        self.assertEqual(found["entries"], [{"path": asset.PATH, "mode": "100644", "blob": blob,
                                             **asset.facts(asset.versions()[0])}])
        self.assertEqual(found["inventory_sha256"], hashlib.sha256(hs.canonical(found["entries"])).hexdigest())
        (checkout / asset.PATH).write_bytes(b"not a pointer")
        self.git(checkout, "commit", "--quiet", "-am", "corrupt pointer")
        with self.assertRaisesRegex(hs.ScenarioError, "canonical pointer"):
            scenario.inventory(client)


class RunnerTests(unittest.TestCase):
    def run_main(self, *args, lfs="/nonexistent/git-lfs"):
        with tempfile.TemporaryDirectory() as directory:
            status = scenario.main(["lfs-delivery-scenario.py", "--evidence-dir", directory, "--git-lfs", lfs, *args])
            return status, json.loads((Path(directory) / "evidence.json").read_text())

    def test_missing_client_fails_before_any_case(self):
        status, record = self.run_main("--require-all")
        self.assertEqual(status, 1)
        self.assertIn("git-lfs", record["error"])
        self.assertEqual(record["cases"], [])

    def test_partial_unknown_and_listed_selections(self):
        status, record = self.run_main("--require-all", "--case", "shared-cache")
        self.assertEqual(status, 1)
        self.assertIn("required cases skipped", record["error"])
        status, record = self.run_main("--case", "no-such-case")
        self.assertIn("unknown cases", record["error"])
        self.assertEqual([case.name for case in scenario.CASES],
                         ["checkout-history", "custody-restore", "shared-cache", "failure-recovery",
                          "returned-review"])


class RealClientTests(unittest.TestCase):
    git_lfs = None
    evidence_dir = None

    def test_every_case_passes_with_the_official_clients_and_no_credential_in_evidence(self):
        with tempfile.TemporaryDirectory() as scratch:
            directory = self.evidence_dir or scratch
            backend = scenario.ClientBackend(lfs=self.git_lfs)
            status = scenario.main(["lfs-delivery-scenario.py", "--require-all", "--git-lfs", str(self.git_lfs),
                                    "--evidence-dir", str(directory)], backend=backend)
            text = (Path(directory) / "evidence.json").read_text()
            record = json.loads(text)
        self.assertEqual(status, 0, record.get("error") or [c.get("error") for c in record["cases"]])
        self.assertEqual([case["id"] for case in record["cases"]], [case.name for case in scenario.CASES])
        for case in record["cases"]:
            self.assertEqual(case["status"], "passed")
            self.assertGreater(case["assertions"], 0)
            self.assertIn("remote_counts", case["measurements"])
            self.assertIn("peak_child_rss_kib", case["measurements"])
            self.assertIn("storage_bytes", case["measurements"])
        versions = record["backend_identities"]["versions"]
        self.assertTrue(versions["git_lfs"].startswith("git-lfs/"))
        self.assertTrue(backend.issued, "credentials were issued")
        for secret in backend.issued:
            self.assertNotIn(secret, text)
        shared = next(case for case in record["cases"] if case["id"] == "shared-cache")
        self.assertEqual({k: v["downloads"] for k, v in shared["measurements"]["transfers"].items()},
                         {"first": 1, "warm": 0})
        print(json.dumps({"kind": "local_fixture", "versions": versions, "assertions": record["assertions"],
                          "cases": {case["id"]: case["assertions"] for case in record["cases"]}}), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--git-lfs")
    group.add_argument("--download-lfs", action="store_true")
    parser.add_argument("--evidence-dir", type=Path, help="keep the real-client scenario evidence here")
    args = parser.parse_args()
    with custody_tests.selected_lfs(args) as binary:
        suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(cls) for cls in (
            RemoteTests, GateTests, PublicationTests, InventoryTests, RunnerTests))
        if binary:
            RealClientTests.git_lfs = binary
            RealClientTests.evidence_dir = args.evidence_dir
            suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(RealClientTests))
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        sys.exit(0 if result.wasSuccessful() and result.testsRun and not result.skipped else 1)
