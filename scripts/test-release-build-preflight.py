#!/usr/bin/env python3
"""release-build-preflight.py on the tree and on disposable broken copies; no network or Docker."""
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("preflight", ROOT / "scripts/release-build-preflight.py")
PREFLIGHT = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PREFLIGHT)
# Everything Dockerfile.worker's product targets take from the context, plus
# what check-worker-candidate.py reads.
WORKER_FILES = ("Dockerfile.worker", ".dockerignore", "scripts/worker-init-volumes.sh",
                "vendor/aq-git-0.2.0/git-2.56.0.tar.xz", "vendor/git-candidate.json",
                "vendor/aq-worker-source.tar.gz", "vendor/worker-candidate.json",
                "vendor/worker-candidate.sha256", "vendor/worker-contracts.json",
                "vendor/worker-native-sources.sha256")


class TreeTests(unittest.TestCase):
    def test_the_tree_passes_and_covers_every_product_dockerfile(self):
        defects, summary = PREFLIGHT.preflight(ROOT)
        self.assertEqual(defects, [])
        worker = summary["dockerfiles"]["Dockerfile.worker"]["context_sources"]
        self.assertIn("vendor/worker-native-sources.sha256", worker)
        self.assertGreaterEqual(summary["dockerfiles"]["Dockerfile"]["checked_pins"], 2)
        self.assertRegex(summary["worker_source_revision"], "^[0-9a-f]{40}$")

    def test_ci_only_stages_are_not_required(self):
        # The release stage copies manifest.json, which release.yml writes; the
        # server target does not reach it.
        stages = PREFLIGHT.stages((ROOT / "Dockerfile").read_text())
        names = [stages[i][0] for i in PREFLIGHT.reached(stages, "server")]
        self.assertIn("build", names)
        self.assertNotIn("release", names)


class WorkerTreeTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="aq-release-preflight-")))
        for name in WORKER_FILES:
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / name, self.root / name)
        contracts = json.loads((ROOT / "vendor/worker-contracts.json").read_text())
        packages = [f"{p['name']}-{p['version']}" for p in contracts["packages"]]
        # The shared manual-session sources check-worker-candidate.py compares.
        packages += [f"{name}-0.1.0" for name in ("aq-manual-session", "aq-agent-channel", "aq-handoff-note")]
        for name in dict.fromkeys(packages):
            shutil.copytree(ROOT / "vendor" / name, self.root / "vendor" / name)

    def worker_defects(self):
        defects, _, _ = PREFLIGHT.check_dockerfile(self.root, "Dockerfile.worker", ["worker", "synthetic-runtime"])
        try:
            PREFLIGHT.check_worker(self.root)
        except (ValueError, KeyError, OSError) as error:
            defects.append(f"worker candidate: {error}")
        return defects

    def test_the_copied_worker_inputs_pass(self):
        self.assertEqual(self.worker_defects(), [])

    def test_a_missing_vendor_manifest_fails(self):
        (self.root / "vendor/worker-candidate.sha256").unlink()
        defects = self.worker_defects()
        self.assertIn("Dockerfile.worker: COPY source vendor/worker-candidate.sha256 is missing from the tree",
                      defects)

    def test_a_missing_native_source_inventory_fails(self):
        (self.root / "vendor/worker-native-sources.sha256").unlink()
        self.assertTrue(any(d.startswith("worker candidate:") and "worker-native-sources.sha256" in d
                            for d in self.worker_defects()))

    def test_stale_native_source_digests_fail(self):
        path = self.root / "vendor/worker-native-sources.sha256"
        path.write_text(path.read_text().replace(path.read_text()[:64], "0" * 64, 1))
        self.assertTrue(any("native worker sources disagree" in d for d in self.worker_defects()))

    def test_dockerfile_native_checksum_command_rejects_mismatch(self):
        # Exercise the same sha256sum check as Dockerfile.worker's build stage,
        # against actual archive members, without needing Docker or compiling.
        build = self.root / "extracted"
        build.mkdir()
        inventory = self.root / "vendor/worker-native-sources.sha256"
        with tarfile.open(self.root / "vendor/aq-worker-source.tar.gz") as archive:
            for line in inventory.read_text().splitlines():
                _, name = line.split("  ", 1)
                path = build / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(archive.extractfile(name).read())
        command = ["sha256sum", "--check", str(inventory)]
        accepted = subprocess.run(command, cwd=build, capture_output=True, text=True)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(accepted.stdout.count(": OK"), len(inventory.read_text().splitlines()))
        text = inventory.read_text()
        inventory.write_text("0" * 64 + text[64:])
        refused = subprocess.run(command, cwd=build, capture_output=True, text=True)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("crates/aq-worker/Cargo.toml: FAILED", refused.stdout)
        self.assertIn("computed checksum did NOT match", refused.stderr)

    def test_a_stale_archive_checksum_file_fails(self):
        (self.root / "vendor/worker-candidate.sha256").write_text("0" * 64 + "  aq-worker-source.tar.gz\n")
        self.assertTrue(any(d.startswith("worker candidate:") for d in self.worker_defects()))

    def test_a_stale_inline_pin_fails(self):
        dockerfile = self.root / "Dockerfile.worker"
        text = dockerfile.read_text()
        pinned = PREFLIGHT.PIN.search(text)[1]
        dockerfile.write_text(text.replace(pinned, "f" * 64))
        self.assertTrue(any("stale checksum for vendor/aq-git-0.2.0/git-2.56.0.tar.xz" in d
                            for d in self.worker_defects()))

    def test_a_dockerignored_context_source_fails(self):
        with (self.root / ".dockerignore").open("a") as ignore:
            ignore.write("vendor/worker-candidate.sha256\n")
        self.assertIn("Dockerfile.worker: COPY source vendor/worker-candidate.sha256 is excluded by .dockerignore",
                      self.worker_defects())

    def test_a_missing_target_fails(self):
        defects, _, _ = PREFLIGHT.check_dockerfile(self.root, "Dockerfile.worker", ["no-such-target"])
        self.assertEqual(defects, ["Dockerfile.worker: no build target 'no-such-target'"])


if __name__ == "__main__":
    unittest.main()
