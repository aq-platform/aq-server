#!/usr/bin/env python3
"""Local driver/negative tests; --git-lfs also exercises a real Unix checkpoint channel.

These are fixture results, never native-worker/image results. --download-lfs
downloads only the manifest-pinned public archive to a temporary directory.
"""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import shlex
import socketserver
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
import urllib.request
from unittest.mock import patch

import handoff_scenarios as hs
import lfs_custody_fixture as asset
import lfs_custody_gate as gate


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


driver = load("lfs_custody_smoke", "lfs-custody-smoke.py")
agent = load("handoff_fixture_agent", "handoff-fixture-agent.py")


class FixtureTests(unittest.TestCase):
    def test_history_writes_raw_bytes_and_records_every_revision(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            bodies, messages = [], []

            def record(message):
                bodies.append((work / asset.PATH).read_bytes())
                messages.append(message)
                return str(min(len(messages), 3)) * 40
            seen = asset.history(work, record)
            first, second = asset.versions()
            self.assertEqual(bodies, [first, second, first, first])
            self.assertEqual(messages[:3], list(asset.MESSAGES))
            self.assertEqual((work / "design/.gitattributes").read_text(), asset.ATTRIBUTES)
            self.assertEqual(seen["objects"], [asset.facts(first), asset.facts(second)])
            self.assertEqual(seen["materialized"], asset.facts(first))

    def test_existing_asset_is_refused_before_recording(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            (work / asset.PATH).parent.mkdir()
            (work / asset.PATH).write_bytes(b"existing")
            with self.assertRaisesRegex(RuntimeError, "plain base"):
                asset.history(work, lambda _: self.fail("recorded an existing asset"))

    def test_duplicate_commits_and_changed_replay_are_refused(self):
        for commits in (["a" * 40] * 4, [str(n) * 40 for n in range(1, 5)]):
            with self.subTest(commits=commits), tempfile.TemporaryDirectory() as directory:
                values = iter(commits)
                with self.assertRaises(RuntimeError):
                    asset.history(directory, lambda _: next(values))

    def test_checkpoint_cannot_replace_materialized_bytes_with_pointer(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)

            def record(_):
                (work / asset.PATH).write_bytes(asset.pointer(asset.versions()[0]))
                return "a" * 40
            with self.assertRaisesRegex(RuntimeError, "materialized"):
                asset.history(work, record)

    def test_raw_pointer_validation_includes_reverted_intermediate_and_newline(self):
        revisions = {name: name for name in ("revision-1", "revision-2", "revert")}
        first, second = asset.versions()
        blobs = {"revision-1": asset.pointer(first), "revision-2": asset.pointer(second), "revert": asset.pointer(first)}
        self.assertEqual(asset.verify_blobs(lambda rev, _: blobs[rev], revisions),
                         [asset.facts(first), asset.facts(second)])
        for label in blobs:
            for wrong in (blobs[label].rstrip(), blobs[label].replace(b"\n", b"\r\n"),
                          first, b"", asset.pointer(b"corrupt")):
                with self.subTest(label=label, wrong_size=len(wrong)):
                    changed = {**blobs, label: wrong}
                    with self.assertRaisesRegex(RuntimeError, label):
                        asset.verify_blobs(lambda rev, _: changed[rev], revisions)

    def test_worktree_config_is_explicit_and_keeps_original_document(self):
        document = {"schema_version": 1, "executor": {"kind": "fixture"}}
        got = driver.native_config(document, Path("/runtime"), Path("/worker-one/repos"))
        self.assertEqual(got["node_git"]["git"], "/runtime/git-runtime/bin/git")
        self.assertEqual(got["node_git"]["repositories"], "/worker-one/repos")
        self.assertEqual(got["executor"], {"kind": "fixture"})
        with self.assertRaisesRegex(hs.ScenarioError, "unchanged X7"):
            driver.native_config(got, Path("/runtime"), Path("/elsewhere"))

    def test_secondary_policy_advances_revision_and_keeps_other_tables_and_definitions(self):
        import tomllib
        text = ('[intelligence]\nrevision = 2\n[profiled_execution]\nrevision = 1\n'
                'projects = [{"project_id" = "parent"}]\n'
                'definition_bodies = [{"id" = "retained"}]\n[result_media]\nroot = "/var/lib/aq/media"\n')
        policy = {"project_id": "secondary", "retention_handle": "handle"}
        got = tomllib.loads(driver.secondary_policy(text, policy))
        self.assertEqual(got["profiled_execution"]["revision"], 2)
        self.assertEqual(got["profiled_execution"]["projects"], [{"project_id": "parent"}, policy])
        self.assertEqual(got["profiled_execution"]["definition_bodies"], [{"id": "retained"}])
        self.assertEqual(got["intelligence"], {"revision": 2})
        self.assertEqual(got["result_media"], {"root": "/var/lib/aq/media"})
        with self.assertRaisesRegex(hs.ScenarioError, "revision changed shape"):
            driver.secondary_policy(text.replace("[profiled_execution]\nrevision", "[profiled_execution]\n\nrevision"), policy)

    def test_lfs_profile_generation_qualifies_the_runtime_and_harness_before_pinning(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "profiled.py").write_text(
                "CAPABILITIES=[{'id':'ordinary','version':1}]\n"
                "def configure(): return {'runtime':CAPABILITIES,'harness':CAPABILITIES}\n")
            raw = subprocess.check_output([sys.executable, "-c", driver.PROFILED_LFS, directory, "configure"], text=True)
            got = json.loads(raw)
            expected = [{"id": "ordinary", "version": 1}, {"id": "lfs_v1", "version": 1}]
            self.assertEqual(got, {"runtime": expected, "harness": expected})
            # The ordinary generator remains opt-in free for X7 and normal repos.
            ordinary = load("ordinary_profiled", "profiled.py")
            self.assertNotIn({"id": "lfs_v1", "version": 1}, ordinary.CAPABILITIES)

    def test_fixture_is_in_the_snapshotted_template(self):
        runtime = load("checkpoint_runtime", "checkpoint-runtime.py")
        self.assertIn("scripts/lfs_custody_fixture.py", runtime.CONTEXT_FILES)
        dockerfile = (hs.ROOT / "Dockerfile.worker").read_text()
        self.assertIn("COPY scripts/lfs_custody_fixture.py /opt/aq/bin/lfs_custody_fixture.py", dockerfile)

    def test_empty_unknown_and_skipped_selection_fail(self):
        with self.assertRaises(hs.SelectionError):
            hs.select([], [], require_all=True)
        with self.assertRaises(hs.SelectionError):
            hs.select(driver.CASES, ["unknown"], require_all=True)
        cases = [*driver.CASES, hs.Case("other", lambda _: None)]
        with self.assertRaises(hs.SelectionError):
            hs.select(cases, [driver.CASES[0].name], require_all=True)


class GateTests(unittest.TestCase):
    def test_push_evidence_requires_real_git_acceptance_and_an_exact_task_ref(self):
        coordinator = gate.Coordinator()
        reference = "refs/heads/aq/" + "12345678-1234-4234-8234-123456789abc"
        line = ("0" * 40 + " " + "a" * 40 + " " + reference + "\0report-status\n").encode()
        request = f"{len(line) + 4:04x}".encode() + line + b"0000pack"
        response = ("unpack ok\nok " + reference + "\n").encode()
        coordinator.record_push("/repository/git-receive-pack", request, 200, response)
        coordinator.record_push("/repository/git-receive-pack", request, 200, b"ng ref refused")
        coordinator.record_push("/repository/git-receive-pack", b"not a packet", 200, response)
        self.assertEqual([event["accepted"] for event in coordinator.snapshot()["events"]], [True, False])

    def test_bad_rules_are_refused(self):
        coordinator = gate.Coordinator()
        for rule in ({}, {"suffix": "/candidate", "point": "sleep", "accepted_only": True},
                     {"suffix": "", "point": "request", "accepted_only": False}):
            with self.assertRaises(ValueError):
                coordinator.arm(rule)

    def test_missing_or_error_reply_does_not_trigger_acceptance_boundary(self):
        coordinator = gate.Coordinator()
        coordinator.arm({"suffix": "/candidate", "point": "response", "accepted_only": True})
        for status, body in ((409, b'{"missing":[{}]}'), (200, b'{"missing":[{}]}'),
                             (500, b'{"missing":[]}'), (200, b'[]'), (200, b'not-json')):
            self.assertTrue(coordinator.boundary("response", "POST", "/candidate", {}, status, body))
        self.assertEqual(coordinator.snapshot()["events"], [])

    def test_reached_boundary_has_no_credential_or_body_and_abort_discards_reply(self):
        coordinator = gate.Coordinator()
        coordinator.arm({"suffix": "/candidate", "point": "response", "accepted_only": True})
        # Credential-like values are built, never literal fixtures.
        headers = {"authorization": "Bearer " + "aq" + "a_" + "0" * 32, "aq-operation": "generated-operation"}
        with ThreadPoolExecutor() as pool:
            pending = pool.submit(coordinator.boundary, "response", "POST", "/candidate?ignored=value", headers,
                                  200, b'{"ok":true,"result":{"retention_state":"active"}}')
            deadline = time.monotonic() + 5
            while not coordinator.snapshot()["events"] and time.monotonic() < deadline:
                threading.Event().wait(.005)
            try:
                self.assertFalse(pending.done())
                snapshot = coordinator.snapshot()
                self.assertEqual(snapshot["events"][0]["identity"], {"aq-operation": "generated-operation"})
                self.assertNotIn("Bearer", json.dumps(snapshot))
                self.assertEqual(snapshot["events"][0]["path"], "/candidate")
            finally:
                coordinator.finish(True)
            self.assertFalse(pending.result())

    def test_real_proxy_process_holds_after_peer_acceptance_and_loses_response(self):
        reached = threading.Event()

        class Peer(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                reached.set()
                data = b'{"missing":[]}'
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        with tempfile.TemporaryDirectory() as directory:
            server = ThreadingHTTPServer(("127.0.0.1", 0), Peer)
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            process = subprocess.Popen([sys.executable, str(Path(gate.__file__)), "--listen", "127.0.0.1:0",
                                        "--upstream", f"http://127.0.0.1:{server.server_port}", "--control-port", "0",
                                        "--ready-file", directory + "/ready.json"])
            try:
                ready = Path(directory) / "ready.json"
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    threading.Event().wait(.005)
                endpoints = json.loads(ready.read_text())
                control = f"http://127.0.0.1:{endpoints['control'][1]}"
                request = urllib.request.Request(control + "/arm", json.dumps(
                    {"suffix": "/checkpoint", "point": "response", "accepted_only": True}).encode())
                with urllib.request.urlopen(request) as response:
                    self.assertEqual(response.status, 200)

                def upload():
                    client = http.client.HTTPConnection("127.0.0.1", endpoints["proxy"][1], timeout=5)
                    try:
                        client.request("POST", "/checkpoint", b"exact request bytes")
                        return client.getresponse().read()
                    finally:
                        client.close()

                with ThreadPoolExecutor() as pool:
                    pending = pool.submit(upload)
                    self.assertTrue(reached.wait(5))
                    try:
                        self.assertFalse(pending.done())
                    finally:
                        request = urllib.request.Request(control + "/finish", b'{"abort":true}')
                        urllib.request.urlopen(request).close()
                    with self.assertRaises(http.client.RemoteDisconnected):
                        pending.result()
            finally:
                process.terminate()
                process.wait()
                server.shutdown()
                server.server_close()
                thread.join()


class DriverTests(unittest.TestCase):
    """Recorded backend judgements, explicitly not image execution."""

    def test_secondary_backup_releases_only_its_consumer_and_restores_after_restart(self):
        backend = driver.ImageBackend(env={})
        source = {"repository_id": "secondary", "binding_generation": 1, "head": "c" * 40,
                  "upstream": "/disposable/upstream", **asset.facts(asset.secondary_bytes())}
        backend.secondary = source
        backend.server = "http://fixture.invalid"
        events, captured, handles, pins = [], {}, {}, []
        handles["source"] = {"id": "source", "generation": 1, "state": "active", "refs": []}
        references = [{"repository_id": source["repository_id"], "binding_generation": 1,
                       "head": source["head"], "objects": [asset.facts(asset.secondary_bytes())]}]

        def http(url, body):
            events.append(url.rsplit("/", 1)[-1])
            if url.endswith("lfs-backups"):
                backup = body["backup_id"]
                if backup not in captured:
                    captured[backup] = body.copy()
                    pin = "pin-" + backup
                    handles[pin] = {"id": pin, "generation": 1, "state": "active", "refs": []}
                    pins.append({"backup": backup, "handle": pin})
                self.assertEqual(captured[backup], body)
                return 200, {"references": references}
            backup = url.rsplit("/", 2)[-2]
            if url.endswith("/restore"):
                self.assertEqual(handles["pin-" + backup]["state"], "active")
                return 200, {"restored": references}
            handles["pin-" + backup]["state"] = "released"
            return 200, {"released": 1}

        def rpc(repository, operation, params, **_):
            self.assertEqual(repository, "secondary")
            if operation == "retention.release":
                self.assertEqual(params["handle_id"], "source")
                handles["source"]["state"] = "released"
                return {}
            if "handle_id" in params:
                return handles[params["handle_id"]]
            return {"next_after": None, "handles": list(handles.values())}

        backend.http = http
        backend.git_rpc = rpc
        backend.rows = lambda *args, **kwargs: pins
        backend.wait = lambda _, check, seconds: self.assertTrue(check())
        backend.compose = lambda *args, **kwargs: events.append(kwargs["label"])
        backend.run = lambda *args, **kwargs: events.append(kwargs["label"])
        backend.quiesce = lambda worker: events.append("quiesced " + worker["name"])
        ctx = hs.Context(driver.CASES[0], backend, time.monotonic)
        workers = [{"name": name, "repositories": "/absent-fixture/" + name,
                    "store": "/absent-fixture/" + name + "/native"} for name in ("one", "two")]
        try:
            backend.backup_secondary(ctx, "task", *workers)
            self.assertEqual(len(captured), 2)
            self.assertEqual(sum(h["state"] == "active" for h in handles.values()), 1)
            self.assertEqual(events.count("release"), 2)
            self.assertLess(events.index("quiesced two"), events.index("secondary-cold-two"))
            self.assertLess(events.index("secondary-git-restart"), len(events) - 1)
            self.assertEqual(ctx.timeline[-1]["event"], "secondary_final_backup_restored")
        finally:
            hs.run_teardown(ctx.teardown, [])

    def test_secondary_backup_verification_rejects_missing_wrong_revision_and_corrupt_object(self):
        backend = driver.ImageBackend(env={})
        backend.secondary = {"repository_id": "secondary", "binding_generation": 1, "head": "c" * 40,
                             **asset.facts(asset.secondary_bytes())}
        reference = {"repository_id": "secondary", "binding_generation": 1, "head": "c" * 40,
                     "objects": [asset.facts(asset.secondary_bytes())]}
        for wrong in ([], [{**reference, "repository_id": "parent"}], [{**reference, "objects": []}],
                      [{**reference, "binding_generation": 2}], [{**reference, "head": "d" * 40}]):
            with self.subTest(wrong=wrong):
                ctx = hs.Context(driver.CASES[0], backend, time.monotonic)
                with self.assertRaises(AssertionError):
                    backend.verify_secondary_backup(ctx, {"restored": wrong})

    def test_secondary_backup_cleanup_is_registered_before_capture_or_verification_can_fail(self):
        for failure in ("capture", "coverage"):
            with self.subTest(failure=failure):
                backend = driver.ImageBackend(env={})
                backend.server = "http://fixture.invalid"
                backend.secondary = {"repository_id": "secondary"}
                released = []

                def http(url, body):
                    if url.endswith("/release"):
                        released.append(url)
                        return 200, {}
                    if failure == "capture":
                        raise hs.ScenarioError("capture reply lost")
                    return 200, {"references": []}

                backend.http = http
                ctx = hs.Context(driver.CASES[0], backend, time.monotonic)
                with self.assertRaises((hs.ScenarioError, AssertionError)):
                    backend.backup_secondary(ctx, "task", {}, {})
                self.assertTrue(hs.run_teardown(ctx.teardown, []))
                self.assertEqual(len(released), 1)

    def test_cleanup_reaps_disposable_processes_by_private_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = root / "guard.py"
            ready = root / "child"
            script.write_text("import pathlib,subprocess,sys\n"
                              "child=subprocess.Popen([sys.executable,'-c','import signal; signal.pause()'])\n"
                              f"pathlib.Path({str(ready)!r}).write_text(str(child.pid))\n"
                              "sys.stdin.buffer.read()\n")
            process = subprocess.Popen([sys.executable, str(script)], stdin=subprocess.PIPE, start_new_session=True)
            try:
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    threading.Event().wait(.005)
                child = int(ready.read_text())
                self.assertIn(process.pid, [pid for pid, _ in driver.scoped_processes([root])])
                self.assertIn(child, [pid for pid, _ in driver.scoped_processes([root])])
                retained = driver.scoped_processes([root])
                # The guard dies first; its child no longer has a scoped
                # ancestor or path. The retained identity still ends it.
                process.kill()
                process.wait()
                report = driver.reap_fixture_processes([root], retained)
                self.assertEqual(report, {"forced_fixture_processes": 1, "remaining": 0})
                self.assertLess(process.wait(), 0)
                self.assertNotIn(os.getpid(), [pid for pid, _ in driver.scoped_processes([root])])
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
                process.stdin.close()

    def test_state_scope_diagnostics_name_the_process_holding_a_slot_flock(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            current = root / "slots/1/current"
            second = root / "nodes/node/slots/2/current"
            current.mkdir(parents=True)
            second.mkdir(parents=True)
            holder = subprocess.Popen(
                [sys.executable, "-c", "import fcntl,os,sys; fd=os.open(sys.argv[1], os.O_RDONLY); "
                 "fcntl.flock(fd, fcntl.LOCK_EX|fcntl.LOCK_NB); print(flush=True); sys.stdin.read()",
                 str(current)], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            try:
                holder.stdout.readline()
                found = driver.state_scope_holders(root)
                self.assertEqual(set(found), {str(current), str(second)})
                self.assertEqual(found[str(second)], [])
                [entry] = [h for h in found[str(current)] if h["pid"] == holder.pid]
                self.assertTrue(entry["flock"])
                self.assertEqual(entry["ppid"], os.getpid())
            finally:
                holder.stdin.close()
                holder.wait()
        self.assertEqual(driver.state_scope_holders(Path("/nonexistent-aq-scope")), {})
        log = "x\nslot=1 recovery failed, retrying in 60s: native state scope already owned\nok\nattempt failed\n"
        self.assertEqual(driver.recovery_events(log), [
            "slot=1 recovery failed, retrying in 60s: native state scope already owned", "attempt failed"])

    def test_teardown_owner_stops_a_live_agent_before_the_service(self):
        from types import SimpleNamespace
        backend = driver.ImageBackend(env={})
        backend.nodes["worker-two"] = SimpleNamespace(process=SimpleNamespace(poll=lambda: None))
        backend.socket = "/fixture/sandbox.sock"
        events = []
        backend.machine_action = lambda worker, kind: events.append(kind)
        backend.wait = lambda _, check, seconds: self.assertTrue(check())
        backend.run = lambda *args, **kwargs: events.append("sandbox stopped") or ""
        backend.stop = lambda worker: events.append("service stopped")
        backend.quiesce({"name": "worker-two"})
        self.assertEqual(events, ["worker.stop", "sandbox stopped", "service stopped"])

    def test_handoff_keeps_predecessor_online_until_stopped_settlement(self):
        backend = driver.ImageBackend(env={}, crash_point="git-accepted")
        worker = {"name": "worker-one"}
        attempt = {"attempt_id": "predecessor"}
        events = []
        handoff = {"reason": "owner_stop", "checkpoint_oid": "d" * 40}
        unsettled = {"effects": "unknown", "retention": "retained", "trigger": None}
        settled = {"effects": "quiescent", "retention": "retained", "trigger": "slot_freed"}
        backend.machine_action = lambda *_: events.append("owner stop")
        backend.interrupt_server = lambda _: events.append("interrupted and restarted")
        backend.stop = lambda _: events.append("service stopped")
        backend.rows = lambda _, attempt_id, label: {
            "lfs-handoff": [handoff], "lfs-handoff-settlement": [unsettled],
        }[label]

        def wait(description, check, _seconds):
            events.append(description)
            if description == "the pushed result and owner-stop handoff":
                return check()
            with self.assertRaisesRegex(hs.ScenarioError, "predecessor settlement so far"):
                check()
            self.assertNotIn("service stopped", events)
            unsettled.update(settled)
            return check()

        backend.wait = wait
        result = backend.graceful_stop(worker, attempt)
        self.assertEqual(events, ["owner stop", "interrupted and restarted", "the pushed result and owner-stop handoff",
                                  "the predecessor's stopped-attempt settlement", "service stopped"])
        self.assertEqual(result["settlement"], settled)

    def test_disposable_delivery_configuration_survives_prepare_replay(self):
        import tomllib
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backend = driver.ImageBackend(env={})
            backend.base = root / "stack"
            environment = {"AQ_DEV_STATE_DIR": str(root / "state"), "AQ_SECRETS_DIR": str(root / "secrets"),
                           "AQ_VAULT_DIR": str(root / "vault"), "AQ_DEV_REPLACE_OPERATOR_SECTION": "1"}
            with patch.dict(os.environ, environment):
                backend.dev.prepare()
                config = root / "vault/config.toml"
                original = config.read_text()
                self.assertEqual(tomllib.loads(original)["delivery"]["git_http_socket"], "/run/aq-git/lfs-boundary.sock")
                playbooks = root / "vault/playbooks.toml"
                playbooks.write_text(original + "\n[playbooks]\nenabled = true\n")
                backend.dev.prepare()
                self.assertEqual(config.read_text(), original)
                self.assertTrue(playbooks.read_text().startswith(original))
                self.assertTrue(tomllib.loads(playbooks.read_text())["playbooks"]["enabled"])

    def test_availability_refresh_continues_with_upstream_offline(self):
        backend = driver.ImageBackend(env={})
        # No Git service is available during this check. Only the disposable
        # server's availability observation endpoint can be used.
        with patch.object(backend, "profiled") as profiled, \
                patch.object(driver.time, "monotonic", side_effect=[100, 114, 115, 118]):
            backend.refresh_sources()
            profiled.assert_not_called()
            backend.configured = True
            backend.refresh_sources()
            backend.refresh_sources()
            profiled.assert_called_once_with("observe")
            profiled.side_effect = [hs.ScenarioError("server restarting"), None]
            backend.refresh_sources()
            backend.refresh_sources()
            self.assertEqual([call.args for call in profiled.call_args_list],
                             [("observe",), ("observe",), ("observe",)])

    def test_historical_read_uses_exact_revision_under_import_handle(self):
        backend = driver.ImageBackend(env={})
        receipt = {"repository_id": "repository", "binding_generation": 7, "retention_handle": "import-handle"}
        revision = "2" * 40
        content = asset.versions()[1]
        expected = asset.facts(content)
        identity = {"repository_id": "repository", "binding_generation": 7,
                    "commit": {"algorithm": "sha1", "hex": revision}}
        inventory = {**identity, "inventory_sha256": "a" * 64}
        backend.git_rpc = lambda *_args, **_kwargs: inventory

        def reply(*args, input, secret, change=None, **_kwargs):
            compile(args[-2], "<trusted Git reader>", "exec")
            request = json.loads(input)
            self.assertEqual((request["operation"], request["expected_binding_generation"]), ("lfs.read", 7))
            self.assertEqual(request["repository_id"], identity["repository_id"])
            self.assertEqual(request["params"], {"commit": identity["commit"], "inventory_sha256": "a" * 64,
                                                 "source": {"kind": "retention", "retention_handle": "import-handle"},
                                                 **expected})
            self.assertEqual(args[-1], str(expected["size"]))
            self.assertTrue(secret)
            header = {"ok": True, "request_id": request["request_id"],
                      "result": {**inventory, **expected, "encoding": "raw", **(change or {})}}
            return json.dumps(header) + "\n" + base64.b64encode(content).decode()

        backend.compose = reply
        self.assertEqual(backend.retained_object(receipt, revision, expected), content)
        for change in ({"repository_id": "other"}, {"binding_generation": 8}, {"commit": {"hex": "3" * 40}}):
            with self.subTest(change=change):
                backend.compose = lambda *args, **kwargs: reply(*args, change=change, **kwargs)
                with self.assertRaisesRegex(hs.ScenarioError, "exact retention handle"):
                    backend.retained_object(receipt, revision, expected)

    def test_enrolled_workers_get_different_git_stores(self):
        from types import SimpleNamespace
        with tempfile.TemporaryDirectory() as directory:
            backend = driver.ImageBackend(env={})
            for name in ("worker-one", "worker-two"):
                home = Path(directory) / name
                home.mkdir()
                config = home / "config"
                config.mkdir()
                (config / "native.json").write_text(json.dumps({
                    "git_root": "/template/git", "node_git": {"repositories": "/shared"},
                    "executor": {"settings": {"host": {"docker_local": {}}}}}))
                backend.nodes[name] = SimpleNamespace(home=home, config_dir=config)
            with patch.object(driver.stack.ImageBackend, "worker", side_effect=lambda name: {"name": name}):
                first, second = backend.worker("worker-one"), backend.worker("worker-two")
            self.assertNotEqual(first["repositories"], second["repositories"])
            for worker in (first, second):
                path = backend.nodes[worker["name"]].config_dir / "native.json"
                document = json.loads(path.read_text())
                self.assertEqual(document["node_git"]["repositories"], worker["repositories"])
                home = str(backend.nodes[worker["name"]].home)
                root = Path(document["git_root"]).resolve(strict=True)
                self.assertTrue(root.is_dir())
                self.assertEqual(root.parent, Path(document["state_dir"]).resolve(strict=True))
                self.assertEqual(root.parent.parent, Path(home).resolve())
                self.assertEqual(root.parent.stat().st_mode & 0o777, 0o700)
                self.assertNotEqual(str(root), worker["repositories"])
                self.assertEqual(document["executor"]["settings"]["host"]["docker_local"]["workspace_bind_paths"],
                                 {"worker_root": home, "daemon_root": home})

    def run_case(self, directory, fault=None, crash_point="none"):
        class Recorded:
            kind = "recorded-lfs-fixture"
            peer_control = "http://fixture.invalid"

            def __init__(self):
                self.crash_point = crash_point
                self.crash_evidence = {"point": crash_point, "boundary": {"events": [{"event": "reached"}]},
                                       "before": [{"import_operation_id": "import-1",
                                                   "custody_receipts": 1 if crash_point == "receipt-recorded" else 0}]}
                self.actions = []
                self.started = []

            def setup(self, defer):
                defer(("remove fixture", lambda: self.actions.append("removed")))

            def identities(self):
                return {"kind": self.kind}

            def diagnostics(self, _):
                return {"kind": self.kind}

            def repository(self, _):
                return hs.Repository(None, None, {"base": "a" * 40})

            def worker(self, name):
                return {"name": name, "node_id": name if fault != "shared_identity" else "same",
                        "store": name if fault != "shared_store" else "same",
                        "repositories": str(Path(directory) / (name if fault != "shared_repositories" else "same"))}

            def store(self, worker):
                return worker["store"]

            def task(self, *_, **__):
                return "task"

            def start(self, worker):
                self.started.append(worker["name"])

            def stop(self, worker):
                self.actions.append("stop " + worker["name"])

            def quiesce(self, worker):
                self.stop(worker)

            def retire_task(self, _):
                self.actions.append("retired")

            def wait_running(self, task, worker):
                return {"task": task, "attempt_id": worker["name"],
                        "base": "a" * 40 if worker["name"] == "worker-one" or fault == "wrong_successor_base" else "d" * 40}

            def grant(self, *_):
                return {"status": 403 if fault == "wrong_grant" else 200}

            def repository_identity(self, *_):
                return "repository"

            def observation(self, phase):
                materialized = asset.facts(asset.versions()[0])
                if phase == "lfs-successor":
                    return {"phase": phase, "materialized": {} if fault == "cold_pointer" else materialized}
                return {"phase": phase, "materialized": materialized,
                        "objects": [asset.facts(data) for data in asset.versions()],
                        "revisions": {"revision-1": "1" * 40, "revision-2": "2" * 40, "revert": "3" * 40}}

            def arm(self):
                self.actions.append("armed")

            def graceful_stop(self, *_):
                return {"reason": "owner_stop", "checkpoint_oid": "d" * 40,
                        "settlement": {"effects": "quiescent", "retention": "retained", "trigger": "slot_freed"}}

            def imports(self, _):
                if fault == "missing_exchange":
                    return []
                return [{"state": "accepted", "custody_receipts": 2 if fault == "duplicate_receipt" else 1,
                         "import_operation_id": "other" if fault == "lost_operation" else "import-1",
                         "base": "a" * 40, "head": "d" * 40,
                         "binding_generation": 2 if fault == "wrong_generation" else 1,
                         "repository_id": "other" if fault == "wrong_repository" else "repository",
                         "receipt": {"operation_id": "other" if fault == "lost_operation" else "import-1",
                                     "repository_id": "repository", "binding_generation": 1,
                                     "base": {"hex": "a" * 40},
                                     "source": {"hex": "e" * 40 if fault == "wrong_receipt_revision" else "d" * 40},
                                     "lfs": {"objects": 1 if fault == "missing_intermediate" else 2}},
                         "missing": [] if fault == "no_negotiation" else [asset.facts(asset.versions()[1])]}]

            def secondary_access(self, worker, attempt, primary):
                if worker["name"] != "worker-two" or len(self.started) != 2:
                    raise hs.ScenarioError("secondary authority must use the active successor, not a retired grant")
                return {"primary_grant": 403 if fault == "secondary_expired_grant" else 200,
                        "secondary_checkpoint": 200 if fault == "secondary_write" else 403,
                        "read": 403 if fault == "secondary_unreadable" else 200,
                        "pointer_matches": fault != "secondary_pointer",
                        "materialized": {} if fault == "secondary_corrupt" else asset.facts(asset.secondary_bytes())}

            def backup_secondary(self, ctx, *_):
                ctx.check(fault != "lost_secondary_backup", "final secondary backup")

            def blob(self, source, revision, path):
                return b"bad pointer" if fault == "bad_pointer" else asset.pointer(asset.versions()[revision == "2" * 40])

            def http(self, _):
                event = {"event": "task_ref_push", "accepted": True, "new": "d" * 40,
                         "reference": "refs/heads/aq/other" if fault == "wrong_ref" else "refs/heads/aq/task"}
                return 200, {"events": [event] * (2 if fault == "duplicate_ref_transition" else 1)}

            def upstream(self, *_, **__):
                return "b" * 40 if fault == "upstream_publication" else "a" * 40

            def block_upstream(self):
                self.actions.append("upstream offline")

            def restore_upstream(self):
                self.actions.append("upstream online")

            def restore_versions(self, worker, attempt, revisions, receipt):
                return [{"revision": revisions[label], **asset.facts(data)} for label, data in
                        zip(("revision-1", "revision-2"), asset.versions(), strict=True)]

        backend = Recorded()
        if fault == "premature_receipt":
            backend.crash_evidence["before"][0]["custody_receipts"] = 1
        fixtures = {name: hs.Fixture(name, lambda: None) for name in driver.CASES[0].fixtures}
        runner = hs.Runner(driver.CASES, fixtures, backend, Path(directory) / "evidence",
                           require_all=True, argv=["recorded-driver-test"])
        status = runner.run([])
        return status, runner.record, backend

    def test_driver_accepts_each_boundary_and_always_cleans_up(self):
        for point in ("none", "pre-acceptance", "git-accepted", "receipt-recorded"):
            with self.subTest(point=point), tempfile.TemporaryDirectory() as directory:
                status, record, backend = self.run_case(directory, crash_point=point)
                self.assertEqual(status, 0, record)
                self.assertGreater(record["assertions"], 20)
                self.assertEqual(backend.actions[-4:], ["stop worker-two", "stop worker-one", "retired", "removed"])
                cold = next(event for event in record["cases"][0]["timeline"] if event["event"] == "cold_head_materialized")
                self.assertEqual(cold["asset_identity"], asset.facts(asset.versions()[0]))
                self.assertIn("Historical restore clones under worker two's grant and reads through the trusted Git retention handle",
                              record["cases"][0]["measurements"]["limits"])

    def test_driver_refuses_contract_failures_and_always_cleans_up(self):
        for fault in ("shared_identity", "shared_store", "shared_repositories", "wrong_grant", "missing_exchange",
                      "duplicate_receipt", "wrong_generation", "missing_intermediate", "no_negotiation", "bad_pointer",
                      "duplicate_ref_transition", "wrong_ref", "upstream_publication", "wrong_successor_base", "cold_pointer",
                      "lost_operation", "premature_receipt", "wrong_repository", "wrong_receipt_revision",
                      "secondary_expired_grant", "secondary_write", "secondary_unreadable", "secondary_corrupt", "secondary_pointer",
                      "lost_secondary_backup"):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                status, record, backend = self.run_case(directory, fault, "git-accepted")
                self.assertEqual(status, 1, record)
                self.assertEqual(record["cases"][0]["status"], "failed")
                self.assertEqual(backend.actions[-1], "removed")
                self.assertEqual(record["outcome"], "failed")


class RealLfsTests(unittest.TestCase):
    git_lfs = None

    def test_real_unix_channel_cleans_both_versions_and_preserves_intermediate_pointer(self):
        class UnixHTTP(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
            daemon_threads = True

        with tempfile.TemporaryDirectory(prefix="lfs-channel-") as directory:
            root = Path(directory)
            repo = hs.plain_parent(root)
            executable = shlex.quote(str(self.git_lfs))
            for key, value in (("filter.lfs.clean", executable + " clean -- %f"),
                               ("filter.lfs.smudge", executable + " smudge -- %f"),
                               ("filter.lfs.process", executable + " filter-process"), ("filter.lfs.required", "true")):
                hs.git(repo.checkout, "config", key, value)
            commits = []

            class Channel(BaseHTTPRequestHandler):
                def log_message(self, *_):
                    pass

                def do_POST(self):
                    body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    hs.git(repo.checkout, "add", "-A")
                    if hs.git(repo.checkout, "write-tree") != hs.git(repo.checkout, "rev-parse", "HEAD^{tree}"):
                        hs.git(repo.checkout, "commit", "-m", body["message"])
                    head = hs.git(repo.checkout, "rev-parse", "HEAD")
                    commits.append(head)
                    data = json.dumps({"commit": head}).encode()
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)

            socket = str(root / "channel.sock")
            server = UnixHTTP(socket, Channel)
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                seen = asset.history(repo.checkout, lambda message: agent.record(socket, message))
            finally:
                server.shutdown()
                server.server_close()
                thread.join()
            self.assertEqual(len(commits), 4)
            self.assertEqual(commits[2], commits[3])
            self.assertEqual(asset.verify_blobs(lambda rev, path: subprocess.check_output(
                ["git", "cat-file", "blob", f"{rev}:{path}"], cwd=repo.checkout), seen["revisions"]), seen["objects"])
            self.assertEqual((repo.checkout / asset.PATH).read_bytes(), asset.versions()[0])
            for data in asset.versions():
                sha = hashlib.sha256(data).hexdigest()
                self.assertEqual((repo.checkout / ".git/lfs/objects" / sha[:2] / sha[2:4] / sha).read_bytes(), data)
            self.assertEqual(hs.git(repo.checkout, "ls-remote", str(repo.remote), "refs/heads/main").split()[0],
                             repo.commits["base"], "fixture never publishes LFS upstream")


@contextmanager
def selected_lfs(args):
    if args.git_lfs:
        yield Path(args.git_lfs).resolve(strict=True)
        return
    if not args.download_lfs:
        yield None
        return
    pin = json.loads((hs.ROOT / "vendor/git-candidate.json").read_text())["git_lfs"]
    with tempfile.TemporaryDirectory(prefix="lfs-fixture-tool-") as directory:
        with urllib.request.urlopen(pin["url"]) as response:
            archive = response.read()
        if hashlib.sha256(archive).hexdigest() != pin["sha256"]:
            raise RuntimeError("Git LFS archive differs from the repository pin")
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as source:
            program = source.extractfile(pin["archive_member"]).read()
        path = Path(directory) / "git-lfs"
        path.write_bytes(program)
        path.chmod(0o755)
        yield path


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--git-lfs")
    group.add_argument("--download-lfs", action="store_true")
    args = parser.parse_args()
    with selected_lfs(args) as binary:
        suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(cls)
                                   for cls in (FixtureTests, GateTests, DriverTests))
        if binary:
            RealLfsTests.git_lfs = binary
            print(json.dumps({"kind": "local_fixture", "git": subprocess.check_output(["git", "--version"], text=True).strip(),
                              "git_lfs": subprocess.check_output([str(binary), "version"], text=True).strip(),
                              "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}), flush=True)
            suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(RealLfsTests))
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        sys.exit(0 if result.wasSuccessful() and result.testsRun and not result.skipped else 1)
