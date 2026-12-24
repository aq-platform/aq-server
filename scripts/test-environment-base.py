#!/usr/bin/env python3
"""The AQ base template's inputs, Dockerfile and `[environment_base]` block, offline."""
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import unittest

spec = importlib.util.spec_from_file_location("environment_base", Path(__file__).with_name("environment-base.py"))
base = importlib.util.module_from_spec(spec)
spec.loader.exec_module(base)

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "deploy/environment-base.example.toml"
IMAGE = "ghcr.io/aq-platform/aq-base@sha256:" + "a" * 64
OS = "ghcr.io/aq-platform/aq-base/aq-sandbox-os@sha256:" + "b" * 64
RUNTIME = "ghcr.io/aq-platform/aq-base/aq-sandbox-runtime@sha256:" + "c" * 64


def manifest(*harnesses):
    return {"schema_version": 1, "platform": "linux/amd64",
            "harnesses": [{"name": n, "version": v, "path": "/opt/aq/harnesses/" + n} for n, v in harnesses]}


def sha(data):
    return hashlib.sha256(data).hexdigest()


class BlockTests(unittest.TestCase):
    def test_the_block_is_the_servers_environment_base_table(self):
        value = base.base(IMAGE, manifest(("codex", "0.177.3"), ("claude", "2.1.318")))
        text = base.toml_block(value, commit="d" * 40, os_image=OS, runtime_image=RUNTIME)
        parsed = tomllib.loads(text)
        # Only the keys aq_environments::commands::Base accepts (deny_unknown_fields).
        self.assertEqual(parsed, {"environment_base": {
            "id": "aq-base", "image": IMAGE,
            "harnesses": [{"harness": "codex", "version": "0.177.3"},
                          {"harness": "claude", "version": "2.1.318"}]}})
        self.assertIn(OS, text)
        self.assertIn("d" * 40, text)

    def test_the_example_has_the_same_shape_and_the_current_harnesses(self):
        example = tomllib.loads(EXAMPLE.read_text())["environment_base"]
        self.assertEqual(set(example), {"id", "image", "harnesses"})
        self.assertEqual(example["id"], base.BASE_ID)
        base.pinned(example["image"], "example")
        rendered = base.base(example["image"], manifest(*[(h["harness"], h["version"]) for h in example["harnesses"]]))
        self.assertEqual(rendered, example)

    def test_a_tag_a_slim_bundle_or_a_bad_version_is_refused(self):
        good = manifest(("codex", "1"))
        for image in ("ghcr.io/aq-platform/aq-base:main", "aq-base@sha256:" + "A" * 64, IMAGE + "\n"):
            with self.assertRaises(ValueError):
                base.base(image, good)
        for bad in ({**good, "runtime_variant": "slim"}, manifest(), {**good, "schema_version": 2},
                    manifest(("codex", '1" ]\n[x]')), manifest(("codex", "1"), ("codex", "2"))):
            with self.assertRaises(ValueError):
                base.base(IMAGE, bad)


class ComposeTests(unittest.TestCase):
    def test_the_base_is_the_os_with_the_runtime_bundle_and_is_checked(self):
        text = base.dockerfile(OS, RUNTIME)
        lines = text.splitlines()
        self.assertEqual(lines[1], "FROM " + OS)
        self.assertEqual(lines[2], f"COPY --from={RUNTIME} /opt/aq /opt/aq")
        run = json.loads(lines[3].removeprefix("RUN "))
        self.assertEqual(run[:2], ["/bin/sh", "-ec"])
        for needed in ('debian:bookworm', '"$(id -u agent)" = 10002', "bwrap", "tmux", "git", "/opt/aq/manifest.json"):
            self.assertIn(needed, run[2])
        with self.assertRaises(ValueError):
            base.dockerfile("aq-sandbox-os:latest", RUNTIME)


class InputTests(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir)
        self.files = {}

    def serve(self, url, data):
        self.files[url] = data

    def download(self, url, destination):
        with open(destination, "xb") as output:
            output.write(self.files[url])

    def archive(self, member, data):
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz") as package:
            info = tarfile.TarInfo(member)
            info.size = len(data)
            package.addfile(info, io.BytesIO(data))
        return stream.getvalue()

    def pins(self):
        inputs = {}
        for name in base.DIRECT:
            data = name.encode()
            self.serve("https://example.invalid/" + name, data)
            inputs[name] = {"url": "https://example.invalid/" + name, "sha256": sha(data)}
        tool = b"#!/bin/sh\necho codex\n"
        packed = self.archive("package/codex", tool)
        self.serve("https://example.invalid/codex.tgz", packed)
        inputs["codex"] = {"url": "https://example.invalid/codex.tgz", "archive_sha256": sha(packed),
                           "archive_member": "package/codex", "sha256": sha(tool)}
        return {"inputs": inputs}

    def test_inputs_are_downloaded_extracted_and_verified(self):
        pins = self.pins()
        base.prepare_inputs(pins, self.dir / "inputs", download=self.download)
        self.assertEqual(sorted(p.name for p in (self.dir / "inputs").iterdir()), sorted([*base.DIRECT, "codex"]))
        self.assertEqual((self.dir / "inputs/codex").read_bytes(), b"#!/bin/sh\necho codex\n")
        self.assertEqual((self.dir / "inputs/codex").stat().st_mode & 0o777, 0o755)

    def test_a_changed_input_or_executable_is_refused(self):
        pins = self.pins()
        self.files[pins["inputs"]["node.tar.xz"]["url"]] = b"other"
        with self.assertRaisesRegex(ValueError, "node.tar.xz"):
            base.prepare_inputs(pins, self.dir / "a", download=self.download)
        self.assertFalse((self.dir / "a/node.tar.xz").exists())
        pins = self.pins()
        pins["inputs"]["codex"]["sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "executable checksum"):
            base.prepare_inputs(pins, self.dir / "b", download=self.download)
        self.assertFalse((self.dir / "b/codex").exists())


class WorkerTests(unittest.TestCase):
    """The vendored worker source is unpacked as a deterministic commit, and
    its pins resolve to every input its package-sandbox.py reads."""

    def test_unpacked_worker_and_its_resolved_pins(self):
        if shutil.which("git") is None:
            self.skipTest("git is not installed")
        commits = []
        for _ in range(2):
            with tempfile.TemporaryDirectory() as work:
                worker = base.unpack_worker(Path(work))
                commits.append(subprocess.check_output(["git", "-C", str(worker), "rev-parse", "HEAD"], text=True))
                self.assertEqual(subprocess.check_output(["git", "-C", str(worker), "status", "--porcelain"]), b"")
                pins = base.resolved_pins(worker)
                package = {}
                exec(compile((worker / "scripts/package-sandbox.py").read_text(), "package-sandbox.py", "exec"),
                     {"__name__": "package_sandbox", "__file__": str(worker / "scripts/package-sandbox.py")}, package)
        self.assertEqual(commits[0], commits[1], "the same source gives the same commit")
        expected = set(package["OS_INPUTS"]) | set(package["RUNTIME_INPUTS"])
        self.assertEqual(set(pins["inputs"]), expected)
        self.assertEqual(set(base.DIRECT) | set(base.EXTRACTED) | {"aqv2"}, expected)
        for name in base.EXTRACTED:
            self.assertTrue(set(pins["inputs"][name]) >= {"url", "archive_sha256", "archive_member", "sha256"})

    def test_the_worker_renders_both_contexts_from_the_unpacked_commit(self):
        if shutil.which("git") is None:
            self.skipTest("git is not installed")
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            worker = base.unpack_worker(work)
            pins = base.resolved_pins(worker)
            inputs = work / "inputs"
            inputs.mkdir()
            # Stand-in bytes with their own digests: the real ones are
            # checked by prepare_inputs and again by the Docker builds.
            for name, pin in pins["inputs"].items():
                (inputs / name).write_bytes(name.encode())
                pin["sha256"] = sha(name.encode())
            namespace = {"__name__": "package_sandbox", "__file__": str(worker / "scripts/package-sandbox.py")}
            exec(compile((worker / "scripts/package-sandbox.py").read_text(), "package-sandbox.py", "exec"), namespace)
            source = namespace["package"]("HEAD", inputs, work / "contexts", pins=pins)
            for kind in ("os", "runtime"):
                self.assertTrue((work / "contexts" / kind / "Dockerfile").is_file())
            dockerfile = (work / "contexts/runtime/Dockerfile").read_text()
            self.assertIn("FROM scratch AS aq-sandbox-runtime", dockerfile)
            self.assertNotIn("@@", dockerfile)
            self.assertIn("useradd --uid 10002 --gid agent", (work / "contexts/os/Dockerfile").read_text())
            self.assertEqual(len(source["archive_sha256"]), 64)


if __name__ == "__main__":
    unittest.main()
