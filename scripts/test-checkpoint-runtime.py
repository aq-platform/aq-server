#!/usr/bin/env python3
"""Local checks of the checkpoint runtime driver and probe, including refusals.

Run: python3 scripts/test-checkpoint-runtime.py -v
Set AQ_CHECKPOINT_TEST_GIT to the pinned aq-git binary to also require CentralBootstrap.
No Docker, sandbox daemon or network is needed; `ci` runs against a fake docker CLI.
"""
import gzip
import hashlib
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import socketserver
import stat
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


driver = load("checkpoint_runtime", "scripts/checkpoint-runtime.py")
probe = load("checkpoint_runtime_probe", "scripts/checkpoint-runtime-probe.py")
REVISION = json.loads((ROOT / driver.CANDIDATE).read_text())["source_revision"]


def sha(data):
    return hashlib.sha256(data).hexdigest()


class Inputs(unittest.TestCase):
    """The pinned worker source is verified before anything is built or extracted."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="aq-checkpoint-inputs-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for name in driver.CONTEXT_FILES:
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / name, self.root / name)

    def replace(self, name, data):
        path = self.root / name
        path.unlink()
        path.write_bytes(data)

    def repin(self, members, comment=REVISION):
        """A self-consistent candidate whose archive holds only `members`."""
        raw = io.BytesIO()
        with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT,
                          pax_headers={"comment": comment}) as tar:
            for name, data in members.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        archive = gzip.compress(raw.getvalue())
        digest = sha(archive)
        candidate = json.loads((ROOT / driver.CANDIDATE).read_text())
        candidate["archive_sha256"] = digest
        self.replace(driver.ARCHIVE, archive)
        self.replace(driver.CANDIDATE, json.dumps(candidate).encode())
        self.replace(driver.SHA_FILE, f"{digest}  aq-worker-source.tar.gz\n".encode())

    def real_members(self):
        with tarfile.open(ROOT / driver.ARCHIVE) as tar:
            return {name: tar.extractfile(name).read() for name in driver.REQUIRED_MEMBERS}

    def test_pinned_inputs_verify(self):
        result = driver.verify_inputs(self.root)
        self.assertEqual(result["source_revision"], REVISION)
        self.assertEqual(sorted(result["members"]), sorted(driver.REQUIRED_MEMBERS))
        self.assertEqual(result["aq_git"]["source_revision"], "71a9f7bd3edf807403d548492361b75c4c70a89e")

    def test_bad_input_hash_refuses(self):
        data = bytearray((self.root / driver.ARCHIVE).read_bytes())
        data[-1] ^= 1
        self.replace(driver.ARCHIVE, bytes(data))
        with self.assertRaisesRegex(driver.InputError, "bad input hash"):
            driver.verify_inputs(self.root)

    def test_missing_artifacts_refuse(self):
        for name in (driver.ARCHIVE, driver.CANDIDATE, driver.SHA_FILE, "scripts/checkpoint-runtime-probe.py"):
            with self.subTest(name=name):
                saved = (self.root / name).read_bytes()
                (self.root / name).unlink()
                try:
                    with self.assertRaisesRegex(driver.InputError, f"missing artifact: .*{re.escape(name)}"):
                        driver.verify_inputs(self.root)
                finally:
                    (self.root / name).write_bytes(saved)

    def test_sha_file_must_match_the_candidate(self):
        self.replace(driver.SHA_FILE, f"{'0' * 64}  aq-worker-source.tar.gz\n".encode())
        with self.assertRaisesRegex(driver.InputError, "disagrees"):
            driver.verify_inputs(self.root)

    def test_embedded_commit_and_missing_member_refuse(self):
        members = self.real_members()
        self.repin(members, comment="0" * 40)
        with self.assertRaisesRegex(driver.InputError, "embedded commit"):
            driver.verify_inputs(self.root)
        del members[driver.QUALIFICATION + "managed_checkpoint_agent.py"]
        self.repin(members)
        with self.assertRaisesRegex(driver.InputError, "lacks tools/qualification/managed_checkpoint_agent.py"):
            driver.verify_inputs(self.root)

    def test_patch_must_match_the_worker_pins(self):
        members = self.real_members()
        members[driver.PATCH] += b"\n"
        self.repin(members)
        with self.assertRaisesRegex(driver.InputError, "tmux patch differs"):
            driver.verify_inputs(self.root)

    def test_dockerfile_drift_refuses(self):
        text = (ROOT / driver.DOCKERFILE).read_text()
        for old, new, message in [
            ("551ab8dea0bf505c0ad6b7bb35ef567cdde0ccb84357df142c254f35a23e19aa", "0" * 64, "tmux source"),
            ("-p aq-worker --bin aq-worker --features project_environments",
             "--features aq-worker/project_environments -p aq-worker --bin aq-worker", "native runtime's worker build"),
            ("FROM worker-base AS checkpoint-runtime", "FROM debian AS checkpoint-runtime", "extend worker-base"),
        ]:
            with self.subTest(message=message):
                self.assertIn(old, text)
                self.replace(driver.DOCKERFILE, text.replace(old, new).encode())
                with self.assertRaisesRegex(driver.InputError, message):
                    driver.verify_inputs(self.root)
        moved = text.replace("FROM worker-base AS worker\n", "FROM worker-base AS worker-moved\n")
        moved += "\nFROM worker-base AS worker\n"
        self.replace(driver.DOCKERFILE, moved.encode())
        with self.assertRaisesRegex(driver.InputError, "follow every product target"):
            driver.verify_inputs(self.root)

    def test_build_context_is_exactly_what_the_dockerfile_copies(self):
        text = (ROOT / driver.DOCKERFILE).read_text()
        copied = set()
        for line in text.splitlines():
            if line.startswith("COPY ") and "--from=" not in line:
                copied.update(word for word in line.split()[1:-1] if not word.startswith("--"))
        self.assertEqual(copied | {driver.DOCKERFILE}, set(driver.CONTEXT_FILES))

    def test_product_stages_only_add_native_source_verification(self):
        main = Path("/aq/main") / driver.DOCKERFILE
        if not main.is_file():
            self.skipTest("no read-only main copy here")
        current = (ROOT / driver.DOCKERFILE).read_text()
        additions = (
            '    && (cd /build && sha256sum --check /candidate/worker-native-sources.sha256) \\\n',
            'COPY --from=build /candidate/worker-native-sources.sha256 /usr/share/agent-q/worker-native-sources.sha256\n',
        )
        for addition in additions:
            self.assertIn(addition, current)
        # The inventory is embedded (generated block), never copied from the context.
        self.assertFalse([line for line in current.splitlines()
                          if line.startswith("COPY ") and "vendor/worker-native-sources.sha256" in line])
        self.assertEqual(current.count("# BEGIN PINNED WORKER NATIVE SOURCES\n"), 1)

        def without_native_evidence(text):
            # Earlier mains copied the inventory from the build context instead.
            text = text.replace(' vendor/worker-native-sources.sha256', '')
            text = re.sub(r"# BEGIN PINNED WORKER NATIVE SOURCES\n.*?# END PINNED WORKER NATIVE SOURCES\n", "",
                          text, flags=re.S)
            for addition in additions:
                text = text.replace(addition, '')
            return text

        self.assertTrue(without_native_evidence(current).startswith(without_native_evidence(main.read_text())),
                        'product changes are limited to native source verification')


class FixtureTests(unittest.TestCase):
    def test_the_eight_agent_and_publication_tests_pass_from_the_verified_archive(self):
        aq_git = os.environ.get("AQ_CHECKPOINT_TEST_GIT") or None
        result = driver.fixture_tests(ROOT, aq_git, require_central=bool(aq_git))
        expected = list(probe.AGENT_TESTS) + (list(probe.CENTRAL_TESTS) if aq_git else [])
        self.assertEqual(result["passed"], sorted(expected))
        self.assertEqual(result["tests_run"], len(expected))
        self.assertEqual(result["skipped"], [])

    def test_central_bootstrap_is_required_when_asked(self):
        with self.assertRaisesRegex(driver.InputError, "CentralBootstrap needs the pinned aq-git"):
            driver.fixture_tests(ROOT, None, require_central=True)
        with self.assertRaisesRegex(driver.InputError, "missing artifact: aq-git"):
            driver.fixture_tests(ROOT, "/nonexistent/aq-git", require_central=True)

    def test_judge_refuses_skips_failures_and_partial_runs(self):
        expected = list(probe.AGENT_TESTS) + list(probe.CENTRAL_TESTS)
        good = {"tests_run": 9, "passed": sorted(expected), "failures": [], "errors": [], "skipped": []}
        self.assertEqual(probe.judge(good, expected)["tests_run"], 9)
        central = probe.CENTRAL_TESTS[0]
        for change, message in [
            ({"tests_run": 9, "passed": sorted(expected)[:-1], "skipped": [central]}, "skipped"),
            ({"failures": [central], "passed": sorted(expected)[:-1]}, "failed"),
            ({"errors": [central], "passed": sorted(expected)[:-1]}, "failed"),
            ({"tests_run": 8, "passed": sorted(probe.AGENT_TESTS)}, "expected exactly"),
            ({"tests_run": 10, "passed": sorted(expected + ["AgentAndPublication.test_extra"])}, "expected exactly"),
        ]:
            with self.subTest(message=message, change=change):
                with self.assertRaisesRegex(probe.ProbeError, message):
                    probe.judge({**good, **change}, expected)


class DaemonInfo(http.server.BaseHTTPRequestHandler):
    info = {}
    images = {}

    def do_GET(self):
        if self.path == "/v1.41/info":
            status, body = 200, self.info
        elif self.path.startswith("/v1.41/images/") and self.path.endswith("/json"):
            image = self.path.split("/")[3]
            status, body = (200, {"Id": image}) if image in self.images else (404, {"message": "no such image"})
        else:
            status, body = 404, {}
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass


class SandboxPrerequisites(unittest.TestCase):
    TEMPLATE = "sha256:" + "a" * 64

    def serve(self, info, images=()):
        temp = tempfile.TemporaryDirectory(prefix="aq-cp-sock-")
        self.addCleanup(temp.cleanup)
        path = str(Path(temp.name) / "podman.sock")
        handler = type("Handler", (DaemonInfo,), {"info": info, "images": set(images)})
        server = socketserver.UnixStreamServer(path, handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(lambda: (server.shutdown(), server.server_close()))
        return path

    good = {"SecurityOptions": ["name=seccomp", "name=rootless"], "CgroupDriver": "systemd",
            "CgroupVersion": "2", "ServerVersion": "5.x"}

    def check(self, path, template=None, owner=None):
        """Probe as the socket's owner. Root-owned sockets (a root test run) appear owned by `owner`."""
        real = os.lstat(path).st_uid
        if not real or owner is not None:
            owner = owner or 10001
            original = probe.Path.lstat

            def lstat(target):
                result = original(target)
                if str(target) != path:
                    return result
                values = list(result)
                values[stat.ST_UID] = owner
                return os.stat_result(values)
            with mock.patch.object(probe.Path, "lstat", lstat):
                return probe.sandbox_prerequisites(path, template, euid=10001)
        return probe.sandbox_prerequisites(path, template)

    def test_dedicated_rootless_daemon_with_template_passes(self):
        path = self.serve(self.good, [self.TEMPLATE])
        result = self.check(path, self.TEMPLATE)
        self.assertEqual(result["template"], self.TEMPLATE)
        self.assertEqual(result["cgroup_version"], "2")

    def test_missing_socket_refuses(self):
        with self.assertRaisesRegex(probe.ProbeError, "missing sandbox socket"):
            probe.sandbox_prerequisites("/nonexistent/aq-sandbox/podman.sock")

    def test_regular_file_and_main_socket_refuse(self):
        with tempfile.NamedTemporaryFile() as plain:
            with self.assertRaisesRegex(probe.ProbeError, "not a Unix socket"):
                probe.sandbox_prerequisites(plain.name)
        with self.assertRaisesRegex(probe.ProbeError, "main Docker socket"):
            probe.sandbox_prerequisites("/var/run/docker.sock")

    def test_wrong_daemon_or_absent_template_refuses(self):
        for info, message in [
            ({**self.good, "SecurityOptions": ["name=seccomp"]}, "not rootless"),
            ({**self.good, "CgroupDriver": "cgroupfs"}, "cgroup v2"),
            ({**self.good, "CgroupVersion": "1"}, "cgroup v2"),
        ]:
            with self.subTest(message=message):
                with self.assertRaisesRegex(probe.ProbeError, message):
                    self.check(self.serve(info))
        with self.assertRaisesRegex(probe.ProbeError, "not on the sandbox daemon"):
            self.check(self.serve(self.good), self.TEMPLATE)

    def test_root_worker_or_foreign_owner_refuses(self):
        path = self.serve(self.good)
        with self.assertRaisesRegex(probe.ProbeError, "must not run as root"):
            probe.sandbox_prerequisites(path, euid=0)
        with self.assertRaisesRegex(probe.ProbeError, "not owned by the worker UID"):
            self.check(path, owner=20002)


class Identity(unittest.TestCase):
    """record/check identities against a disposable layout; a changed byte is refused."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="aq-cp-layout-")
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        metadata, fixture, bin_dir = root / "meta", root / "fixture", root / "bin"
        for directory in (metadata, fixture / "tests", bin_dir):
            directory.mkdir(parents=True)
        programs = {}
        for name in probe.Layout().programs:
            path = bin_dir / name
            path.write_bytes(b"#!/bin/sh\necho " + name.encode() + b"\n")
            path.chmod(0o755)
            programs[name] = str(path)
        for name in probe.FIXTURE_FILES:
            (fixture / name).write_text(name)
        with tarfile.open(ROOT / driver.ARCHIVE) as tar:
            pins = tar.extractfile(driver.PINS).read()
            patch = tar.extractfile(driver.PATCH).read()
        (metadata / "checkpoint-native-pins.json").write_bytes(pins)
        (metadata / "checkpoint-tmux.patch").write_bytes(patch)
        shutil.copy2(ROOT / "vendor/worker-candidate.json", metadata / "worker-candidate.json")
        shutil.copy2(ROOT / "vendor/git-candidate.json", metadata / "git-candidate.json")
        git = json.loads((ROOT / "vendor/git-candidate.json").read_text())
        (metadata / "aq-git-build.json").write_text(json.dumps({
            "version": git["version"], "source_revision": git["source_revision"],
            "archive_sha256": git["archive_sha256"], "binary_sha256": sha(Path(programs["aq-git"]).read_bytes())}))
        self.layout = probe.Layout(programs=programs, fixture=fixture, metadata=metadata)

    def test_identities_record_every_program_and_fixture_file(self):
        identity = probe.identities(self.layout)
        self.assertEqual([row["name"] for row in identity["programs"]], list(probe.Layout().programs))
        self.assertEqual(sorted(identity["fixture"]["files"]), sorted(probe.FIXTURE_FILES))
        self.assertEqual(identity["worker"]["source_revision"], REVISION)

    def test_changed_program_fixture_or_patch_is_refused(self):
        before = probe.identities(self.layout)
        with open(self.layout.programs["tmux"], "ab") as stream:
            stream.write(b"#")
        self.assertNotEqual(probe.identities(self.layout), before)
        with open(self.layout.programs["aq-git"], "ab") as stream:
            stream.write(b"#")
        with self.assertRaisesRegex(probe.ProbeError, "aq-git differs from its build attestation"):
            probe.identities(self.layout)

    def test_missing_program_fixture_or_patch_is_a_missing_artifact(self):
        for path in (self.layout.programs["aq-session-host"], self.layout.fixture / probe.TEST_MODULE,
                     self.layout.metadata / "checkpoint-tmux.patch"):
            with self.subTest(path=str(path)):
                data = Path(path).read_bytes()
                Path(path).unlink()
                try:
                    with self.assertRaisesRegex(probe.ProbeError, "missing artifact"):
                        probe.identities(self.layout)
                finally:
                    Path(path).write_bytes(data)
                    Path(path).chmod(0o755)

    def test_group_writable_program_is_refused(self):
        os.chmod(self.layout.programs["aq-agent"], 0o775)
        with self.assertRaisesRegex(probe.ProbeError, "not a safe installed executable"):
            probe.identities(self.layout)


CONFIG = b'{"architecture":"amd64","config":{"Labels":{"fixture":"checkpoint-template"}}}'


def save_archive(path, entries, files):
    """A `docker save` archive: manifest.json and the named blobs."""
    with tarfile.open(path, "w") as tar:
        for name, data in {"manifest.json": json.dumps(entries).encode(), **files}.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))


FAKE_DOCKER = r"""#!/usr/bin/env python3
import hashlib, io, json, os, sys, tarfile
args = sys.argv[1:]
with open(os.environ["FAKE_DOCKER_LOG"], "a") as log:
    log.write(json.dumps(args) + "\n")
sandbox = args[:1] == ["--host"]
if sandbox:
    args = args[2:]
fail = os.environ.get("FAKE_DOCKER_FAIL", "")
if fail and fail in " ".join(args):
    print("simulated failure", file=sys.stderr)
    sys.exit(1)
config = os.environ["FAKE_CONFIG"].encode()
if args[:2] == ["image", "inspect"] and sandbox:
    # Podman names a loaded image by its config digest.
    print(os.environ.get("FAKE_SANDBOX_ID") or "sha256:" + hashlib.sha256(config).hexdigest())
elif args[:2] == ["image", "inspect"]:
    # A containerd-store build daemon names an image by its manifest digest.
    image = args[-1]
    print(image if image.startswith("sha256:") else "sha256:" + ("b" if "template" in image else "a") * 64)
elif args[:1] == ["run"] and "cat" in args:
    print(os.environ["FAKE_IDENTITY"])
elif args[:1] == ["run"] and "check" in args:
    print(json.dumps({"status": "passed"}))
elif args[:1] == ["save"]:
    blob = "blobs/sha256/" + hashlib.sha256(config).hexdigest()
    with tarfile.open(args[args.index("-o") + 1], "w") as tar:
        for name, data in (("manifest.json", json.dumps([{"Config": blob, "RepoTags": [args[-1]]}]).encode()),
                           (blob, config)):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
"""


class SandboxCleanup(unittest.TestCase):
    """Worker shutdown can leave live or stopped agents on the sandbox daemon."""

    def session(self, *, failures=0, unrelated=False, disappears=False):
        directory = self.enterContext(tempfile.TemporaryDirectory(prefix="aq-cleanup-"))
        session = driver.Session(directory)
        session.socket = "/tmp/test-sandbox.sock"
        session.sandbox_images = ["session-template:candidate"]
        session.host_images = ["host-runtime:candidate"]
        left = {"running-agent", "stopped-agent"}
        attempts = {}

        def docker(argv, **kwargs):
            if argv[:3] == session.sandbox():
                args = argv[3:]
                if args[:1] == ["ps"]:
                    if "--filter" in args:
                        self.assertEqual(args[-1], "ancestor=session-template:candidate")
                        return "\n".join(sorted(left))
                    return "\n".join(sorted(left | ({"unrelated-agent"} if unrelated else set())))
                if args[:2] == ["rm", "-f"]:
                    container = args[2]
                    self.assertIn(container, {"running-agent", "stopped-agent"})
                    attempts[container] = attempts.get(container, 0) + 1
                    if disappears or attempts[container] > failures:
                        left.discard(container)
                    return ""
                if args[:1] == ["rmi"]:
                    self.assertGreater(len(attempts), 0, "remove containers before their image")
                    return ""
            if argv == ["docker", "rmi", "-f", "host-runtime:candidate"]:
                return ""
            self.fail(f"unexpected cleanup command: {argv}")

        session.run = mock.Mock(side_effect=docker)
        return session, left, attempts

    def test_removes_live_and_stopped_agents_with_retries(self):
        session, left, attempts = self.session(failures=1)
        with mock.patch.object(driver.time, "sleep"):
            report = session.cleanup()
        self.assertFalse(left)
        self.assertEqual(attempts, {"running-agent": 2, "stopped-agent": 2})
        self.assertEqual(report["sandbox_containers_remaining"], 0)
        self.assertEqual(report["sandbox_container_ids_remaining"], [])

    def test_permanent_failure_names_every_remaining_container(self):
        session, left, attempts = self.session(failures=100)
        with mock.patch.object(driver.time, "sleep"):
            report = session.cleanup()
        self.assertEqual(report["sandbox_container_ids_remaining"], sorted(left))
        self.assertEqual(report["sandbox_containers_remaining"], 2)
        self.assertEqual(attempts, {"running-agent": 3, "stopped-agent": 3})
        self.assertIn(mock.call(["docker", "rmi", "-f", "host-runtime:candidate"],
                                label="cleanup-host-image", check=False), session.run.call_args_list)

    def test_auto_removal_race_is_success_and_unrelated_containers_are_preserved(self):
        session, left, _ = self.session(unrelated=True, disappears=True)
        with mock.patch.object(driver.time, "sleep"):
            report = session.cleanup()
        self.assertFalse(left)
        self.assertEqual(report["sandbox_container_ids_remaining"], ["unrelated-agent"])

    def test_failed_inventory_is_reported_and_host_cleanup_still_runs(self):
        session, _, _ = self.session()

        def failed_inventory(argv, **kwargs):
            if "ps" in argv:
                raise driver.InputError("sandbox inventory failed")
            return ""

        session.run.side_effect = failed_inventory
        report = session.cleanup()
        self.assertIn("sandbox inventory failed", report["sandbox_cleanup_error"])
        self.assertIn(mock.call(["docker", "rmi", "-f", "host-runtime:candidate"],
                                label="cleanup-host-image", check=False), session.run.call_args_list)


class SavedTemplate(unittest.TestCase):
    """The template's shared identity is the config digest of the saved archive."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="aq-cp-save-")
        self.addCleanup(temp.cleanup)
        self.archive = Path(temp.name) / "template.tar"
        self.digest = sha(CONFIG)

    def test_oci_and_legacy_layouts_name_the_config_digest(self):
        for name in ("blobs/sha256/" + self.digest, self.digest + ".json"):
            save_archive(self.archive, [{"Config": name, "RepoTags": ["t:candidate"]}], {name: CONFIG})
            self.assertEqual(driver.saved_config_digest(self.archive), "sha256:" + self.digest)

    def test_tampered_missing_or_ambiguous_archives_refuse(self):
        name = "blobs/sha256/" + self.digest
        cases = {
            "does not hash to its name": ([{"Config": name}], {name: CONFIG + b" "}),
            "unreadable saved template archive": ([{"Config": name}], {}),
            "holds 2 images, not one": ([{"Config": name}, {"Config": name}], {name: CONFIG}),
            "names no config": ([{}], {name: CONFIG}),
        }
        for message, (entries, files) in cases.items():
            save_archive(self.archive, entries, files)
            with self.assertRaisesRegex(driver.InputError, message):
                driver.saved_config_digest(self.archive)
        self.archive.write_bytes(b"not a tar")
        with self.assertRaisesRegex(driver.InputError, "unreadable saved template archive"):
            driver.saved_config_digest(self.archive)


class Ci(unittest.TestCase):
    """The hosted flow's ordering, failure reporting and cleanup, with a fake docker CLI."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="aq-cp-ci-")
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name)
        bin_dir = self.temp / "bin"
        bin_dir.mkdir()
        (bin_dir / "docker").write_text(FAKE_DOCKER.replace("/usr/bin/env python3", sys.executable))
        (bin_dir / "docker").chmod(0o755)
        self.log = self.temp / "docker.log"
        candidate = json.loads((ROOT / driver.CANDIDATE).read_text())
        identity = {"worker": {key: candidate[key] for key in ("source_revision", "version", "archive_sha256")}}
        self.env = {"PATH": f"{bin_dir}:{os.environ['PATH']}", "FAKE_DOCKER_LOG": str(self.log),
                    "FAKE_IDENTITY": json.dumps(identity), "FAKE_CONFIG": CONFIG.decode()}
        self.sandbox = {"socket": str(self.temp / "podman.sock"), "uid": os.getuid()}
        self.saved = (driver.sandbox_socket, dict(os.environ))
        driver.sandbox_socket = lambda: self.sandbox
        os.environ.update(self.env)
        (self.temp / "podman.sock").write_text("")

    def tearDown(self):
        driver.sandbox_socket = self.saved[0]
        os.environ.clear()
        os.environ.update(self.saved[1])

    def calls(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_passing_flow_builds_loads_launches_and_cleans_up(self):
        record = driver.ci(self.temp / "evidence")
        self.assertEqual(record["status"], "passed")
        calls = self.calls()
        builds = [c[c.index("--target") + 1] for c in calls if c[:1] == ["build"]]
        self.assertEqual(builds, list(driver.TARGETS))
        self.assertIn("CARGO_PROFILE=ci-image", calls[0])
        probe_run = next(c for c in calls if c[:1] == ["run"] and "check" in c)
        self.assertIn("--read-only", probe_run)
        self.assertNotIn("/var/run/docker.sock", " ".join(probe_run))
        self.assertTrue(any(c[:2] == ["--host", "unix://" + self.sandbox["socket"]] and "load" in c for c in calls))
        self.assertTrue(any(c[:1] == ["rmi"] for c in calls), "host images removed")
        self.assertTrue(any(c[2:3] == ["rmi"] for c in calls), "sandbox template removed")
        evidence = json.loads((self.temp / "evidence/checkpoint-runtime.json").read_text())
        self.assertEqual(evidence["status"], "passed")
        # The build daemon's ID (a containerd-store manifest digest) differs from the
        # config digest the sandbox daemon uses; the probe checks the sandbox's ID.
        config = "sha256:" + sha(CONFIG)
        self.assertEqual(evidence["sandbox_template"], {"host_image_id": "sha256:" + "b" * 64,
                                                        "config_digest": config, "sandbox_image_id": config})
        self.assertEqual(probe_run[probe_run.index("--template") + 1], config)

    def test_sandbox_holding_another_template_fails_and_cleans_up(self):
        os.environ["FAKE_SANDBOX_ID"] = "sha256:" + "c" * 64
        with self.assertRaisesRegex(driver.InputError, "sandbox daemon holds another template image: sha256:c"):
            driver.ci(self.temp / "evidence")
        calls = self.calls()
        self.assertFalse(any(c[2:3] == ["run"] or (c[:1] == ["run"] and "check" in c) for c in calls))
        self.assertTrue(any(c[2:3] == ["rmi"] for c in calls), "sandbox template removed")
        self.assertTrue(any(c[:1] == ["rmi"] for c in calls), "host images removed")

    def test_failed_probe_fails_clearly_and_still_cleans_up(self):
        os.environ["FAKE_DOCKER_FAIL"] = "check --sandbox-socket"
        with self.assertRaisesRegex(driver.InputError, "runtime probe"):
            driver.ci(self.temp / "evidence")
        calls = self.calls()
        self.assertTrue(any(c[:1] == ["rmi"] for c in calls))
        self.assertTrue(any(c[2:3] == ["rmi"] for c in calls))
        evidence = json.loads((self.temp / "evidence/checkpoint-runtime.json").read_text())
        self.assertEqual(evidence["status"], "failed")
        self.assertIn("runtime probe", evidence["error"])

    def test_failed_build_fails_before_any_launch(self):
        os.environ["FAKE_DOCKER_FAIL"] = "--target checkpoint-template"
        with self.assertRaisesRegex(driver.InputError, "build-checkpoint-template failed"):
            driver.ci(self.temp / "evidence")
        self.assertFalse(any(c[:1] == ["run"] for c in self.calls()))

    def test_missing_docker_or_socket_refuses(self):
        os.environ["PATH"] = str(self.temp / "empty")
        with self.assertRaisesRegex(driver.InputError, "docker CLI not found"):
            driver.ci(self.temp / "evidence")
        os.environ["PATH"] = self.env["PATH"]
        driver.sandbox_socket = self.saved[0]
        os.environ.pop("AQ_SANDBOX_SOCKET", None)
        with self.assertRaisesRegex(driver.InputError, "AQ_SANDBOX_SOCKET is unset"):
            driver.ci(self.temp / "evidence")
        os.environ["AQ_SANDBOX_SOCKET"] = str(self.temp / "absent.sock")
        with self.assertRaisesRegex(driver.InputError, "missing sandbox socket"):
            driver.ci(self.temp / "evidence")
        # Refused before any build or launch.
        self.assertFalse(self.log.exists() and any(c[:1] in (["build"], ["run"]) for c in self.calls()))


if __name__ == "__main__":
    unittest.main()
