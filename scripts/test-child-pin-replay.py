#!/usr/bin/env python3
"""Local fixture/negative tests; no daemon, credentials or peer required."""
import copy
import io
import itertools
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import child_pin_replay as replay
import handoff_scenarios as hs


def fixture(root, count):
    root.mkdir()
    parent = hs.init(root / "parent")
    modules, children = [], []
    asset = hs.lfs_bytes()
    for i in range(count):
        child = hs.init(root / f"source-{i}")
        files = {"proof": f"private child {i} revision A\n"}
        if i == 0:
            files.update({"design/.gitattributes": hs.LFS_ATTRIBUTES, hs.LFS_PATH: hs.lfs_pointer(asset)})
        a = hs.commit(child, "A", files)
        path = "deps/shared" if i == 0 else f"deps/child{i}"
        modules.append(f'[submodule "child{i}"]\n path = {path}\n url = ../child{i}\n')
        hs.git(parent, "update-index", "--add", "--cacheinfo", f"160000,{a},{path}")
        bundle = f"child-{i}.bundle"
        grant = {"project_id": f"project-{i}", "repository_id": f"repo-{i}", "binding_generation": 1,
                 "access": "read", "base": a, "checkout_head": a,
                 "submodule_v1": {"path": path, "gitlink_oid": a, "parent_repository_id": "parent"}}
        entry = {"grant": grant, "bundle": bundle, "bundle_sha256": None,
                 "current_main": None, "files": {"proof": hs.sha256(files["proof"].encode())}}
        if i == 0:
            (root / "asset.bin").write_bytes(asset)
            grant["lfs_v1"] = {"repository_id": grant["repository_id"], "binding_generation": 1, "checkout_head": a}
            entry["asset"] = {"file": "asset.bin", "entry": {"path": hs.LFS_PATH, "mode": "100644",
                "blob_oid": hs.git(child, "rev-parse", f"{a}:{hs.LFS_PATH}"),
                "sha256": hs.sha256(asset), "size": len(asset)}}
        children.append(entry)
    head = hs.commit(parent, "P", {"source": "actual source bytes\n", ".gitmodules": "".join(modules)})
    blob = hs.git(parent, "rev-parse", "HEAD:.gitmodules")
    for i, entry in enumerate(children):
        child = root / f"source-{i}"
        entry["current_main"] = hs.commit(child, "B", {"proof": f"private child {i} revision B\n"})
        hs.git(child, "bundle", "create", str((root / entry["bundle"]).resolve()), "main")
        entry["bundle_sha256"] = hs.sha256((root / entry["bundle"]).read_bytes())
        shutil.rmtree(child)
    for child in children:
        child["grant"]["submodule_v1"].update(parent_commit=head, modules_blob_oid=blob)
    hs.git(parent, "bundle", "create", str((root / "parent.bundle").resolve()), "main")
    shutil.rmtree(parent)
    document = {"schema_version": 1, "provenance": "authenticated-real-aq-git-custody",
                "parent": {"repository_id": "parent", "commit": head, "modules_blob_oid": blob,
                           "bundle": "parent.bundle", "bundle_sha256": hs.sha256((root / "parent.bundle").read_bytes())},
                "children": children}
    (root / "replay.json").write_text(json.dumps(document))
    return document


def archive(files):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as tar:
        for path, data in files.items():
            entry = tarfile.TarInfo(path)
            entry.size = len(data)
            tar.addfile(entry, io.BytesIO(data))
    return out.getvalue()


class ReplayTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="aq-replay-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_one_and_six_cold_receivers_use_pins_and_materialized_asset(self):
        for count in (1, 6):
            with self.subTest(count=count):
                root = self.root / f"pins-{count}"
                fixture(root, count)
                document = replay.load_fixture(root, count)
                stores = []
                for worker in (1, 2):
                    dest = self.root / f"receiver-{count}-{worker}"
                    dest.mkdir()
                    primary, work, mounts, hashes = replay.materialize(root, document, dest)
                    self.assertEqual(len(mounts), count)
                    self.assertEqual(len(hashes), count + 1)
                    self.assertFalse((work / ".git").exists())
                    self.assertEqual(hs.git(primary, "status", "--porcelain"), "")
                    self.assertEqual((mounts[0][1] / hs.LFS_PATH).read_bytes(), hs.lfs_bytes())
                    self.assertTrue(all(not (path / ".git").exists() for _, path in mounts))
                    stores.append((dest, mounts))
                shutil.rmtree(stores[0][0])
                self.assertEqual((stores[1][1][0][1] / hs.LFS_PATH).read_bytes(), hs.lfs_bytes())

    def test_bad_binding_pin_metadata_and_inventory_fail(self):
        root = self.root / "pins-6"
        good = fixture(root, 6)
        mutations = (
            lambda d: d["children"][0]["grant"].update(access="write"),
            lambda d: d["children"][0]["grant"].update(checkout_head=d["children"][0]["current_main"]),
            lambda d: d["children"][0]["grant"]["submodule_v1"].update(parent_commit="0" * 40),
            lambda d: d["children"][0]["grant"]["submodule_v1"].update(modules_blob_oid="0" * 40),
            lambda d: d["children"][0]["grant"]["submodule_v1"].update(path="../shared"),
            lambda d: d["children"][1]["grant"].update(project_id=d["children"][0]["grant"]["project_id"]),
            lambda d: d["children"][1]["grant"]["submodule_v1"].update(path="deps/shared/nested"),
            lambda d: d["children"][0]["grant"]["lfs_v1"].update(binding_generation=2),
            lambda d: d["children"][0]["asset"]["entry"].update(size=1),
            lambda d: d["children"][0].update(bundle_sha256="0" * 64),
            lambda d: d["children"].pop(),
        )
        for mutate in mutations:
            with self.subTest(mutate=mutate):
                bad = copy.deepcopy(good)
                mutate(bad)
                (root / "replay.json").write_text(json.dumps(bad))
                with self.assertRaises(hs.ScenarioError):
                    replay.load_fixture(root, 6)

    def test_tampered_parent_index_fails_even_if_document_and_bundle_digest_agree(self):
        root = self.root / "pins-1"
        document = fixture(root, 1)
        target = self.root / "tampered"
        target.mkdir()
        primary = replay.receive(target, "parent", root / "parent.bundle", document["parent"]["commit"])
        bad = document["children"][0]["current_main"]
        hs.git(primary, "update-index", "--cacheinfo", f"160000,{bad},deps/shared")
        head = hs.commit(primary, "unauthorized pin")
        document["parent"]["commit"] = head
        document["children"][0]["grant"]["submodule_v1"]["parent_commit"] = head
        hs.git(primary, "branch", "-f", "main", head)
        hs.git(primary, "bundle", "create", str((root / "parent.bundle").resolve()), "main")
        document["parent"]["bundle_sha256"] = hs.sha256((root / "parent.bundle").read_bytes())
        dest = self.root / "receiver"
        dest.mkdir()
        with self.assertRaisesRegex(hs.ScenarioError, "staged pin"):
            replay.materialize(root, document, dest)

    def test_missing_or_corrupt_asset_is_never_reported_as_pass(self):
        root = self.root / "pins-1"
        fixture(root, 1)
        (root / "asset.bin").write_bytes(b"corrupt")
        with self.assertRaises(hs.ScenarioError):
            replay.load_fixture(root, 1)
        (root / "asset.bin").unlink()
        with self.assertRaises(OSError):
            replay.load_fixture(root, 1)

    def test_archive_with_and_without_mounted_entries_has_identical_parent_outputs(self):
        parent = {"work/source": b"parent edit\n", "work/out/hash": b"digest\n"}
        included = {**parent, "work/deps/shared/proof": b"child bytes"}
        outputs, mounted = replay.parent_outputs(archive(included), ["deps/shared"])
        omitted, empty = replay.parent_outputs(archive(parent), ["deps/shared"])
        self.assertEqual(outputs, omitted)
        self.assertEqual(mounted, ["deps/shared/proof"])
        self.assertEqual(empty, [])
        for bad in ("work/../escape", "other/source", "work/.git/config"):
            with self.subTest(bad=bad), self.assertRaises(hs.ScenarioError):
                replay.parent_outputs(archive({bad: b"bad"}), ["deps/shared"])

    def test_empty_partial_unknown_or_missing_fixture_selection_fails_before_docker(self):
        for cases, requested, require in (([], [], False),
            ([hs.Case("one", lambda c: None), hs.Case("six", lambda c: None)], ["one"], True),
            ([hs.Case("one", lambda c: None)], ["unknown"], False)):
            with self.assertRaises(hs.SelectionError):
                hs.select(cases, requested, require_all=require)
        with patch.object(replay.subprocess, "run") as docker:
            result = replay.main(["--fixture-root", str(self.root / "missing"), "--evidence-dir", str(self.root / "evidence"), "--require-all"])
            self.assertEqual(result, 1)
            docker.assert_not_called()

    def test_replay_command_failure_records_failure_and_tears_down(self):
        class Failing(replay.DockerReplay):
            def setup(self, defer):
                pass

            def command(self, *args, binary=False):
                if args[:2] == ("docker", "create"):
                    raise subprocess.CalledProcessError(1, args)
                return "removed"

        root = self.root / "fixtures"
        root.mkdir()
        fixture(root / "pins-1", 1)
        backend = Failing(root)
        case = hs.Case("pins-1", lambda ctx: backend.replay(ctx, 1))
        runner = hs.Runner([case], {}, backend, self.root / "evidence", require_all=True, argv=["replay"])
        self.assertEqual(runner.run([]), 1)
        record = runner.record["cases"][0]
        self.assertEqual(record["status"], "failed")
        self.assertEqual([row["outcome"] for row in record["teardown"]], ["done", "done"])

    def test_driver_checks_export_hashes_and_records_independent_mounts(self):
        for count, (corrupt, failed_exit) in itertools.product((1, 6), ((False, False), (True, False), (False, True))):
            root = self.root / f"fixtures-{count}-{corrupt}-{failed_exit}"
            root.mkdir()
            fixture(root / f"pins-{count}", count)

            class RecordedDocker(replay.DockerReplay):
                def __init__(self, directory):
                    super().__init__(directory)
                    self.containers = {}
                    self.removed = []
                    self.started = []
                    self.waited = []

                def setup(self, defer):
                    self.ids["runtime"] = "recorded Docker responses, not image evidence"

                def command(self, *args, binary=False):
                    if args[:2] == ("docker", "create"):
                        name = args[args.index("--name") + 1]
                        mounts = []
                        for j, arg in enumerate(args):
                            if arg == "--mount":
                                spec = dict(pair.split("=", 1) for pair in args[j + 1].split(",") if "=" in pair)
                                mounts.append({"Source": spec["src"], "Destination": spec["dst"],
                                               "RW": "readonly" not in args[j + 1].split(",")})
                        self.containers[name] = mounts
                        return name
                    if args[:2] == ("docker", "inspect"):
                        if args[-2] == "{{.State.Running}}":
                            self.assert_concurrent()
                            return "true"
                        return json.dumps(self.containers[args[-1]])
                    if args[:2] == ("docker", "start"):
                        self.started.append(args[-1])
                        work = Path(self.containers[args[-1]][0]["Source"])
                        (work / "out").mkdir()
                        (work / "out/ready").touch()
                        return args[-1]
                    if args[:2] == ("docker", "wait"):
                        self.assert_concurrent()
                        for mounts in self.containers.values():
                            if not (Path(mounts[0]["Source"]) / "out/release").is_file() and not self.waited:
                                raise AssertionError("waited before releasing both builds")
                        self.waited.append(args[-1])
                        return "1" if failed_exit else "0"
                    if args[:2] == ("docker", "logs"):
                        return "built"
                    if args[:2] == ("docker", "cp"):
                        mounts = self.containers[args[2].split(":")[0]]
                        files, hashes = {}, {}
                        for mount in mounts[1:]:
                            prefix = "work/" + mount["Destination"].removeprefix("/aq/work/")
                            for path in Path(mount["Source"]).rglob("*"):
                                if path.is_file():
                                    name = str(path.relative_to(mount["Source"]))
                                    files[prefix + "/" + name] = path.read_bytes()
                                    if name == "proof" or name == hs.LFS_PATH:
                                        hashes[prefix.removeprefix("work/") + "/" + name] = hs.sha256(path.read_bytes())
                        files["work/source"] = b"actual source bytes\nparent edit\n"
                        files["work/.gitmodules"] = (Path(mounts[0]["Source"]) / ".gitmodules").read_bytes()
                        files["work/out/hashes.txt"] = ("" if corrupt else "".join(
                            f"{digest}  {name}\n" for name, digest in sorted(hashes.items()))).encode()
                        files["work/out/shell-peak-rss.txt"] = b"VmHWM: 123 kB\n"
                        return archive(files)
                    if args[:2] == ("docker", "rm"):
                        self.removed.append(args[-1])
                        return "removed"
                    raise AssertionError(args)

                def assert_concurrent(self):
                    if len(self.started) != 2:
                        raise AssertionError("both receivers must start before waiting for either")

            backend = RecordedDocker(root)
            case = hs.Case(f"pins-{count}", lambda ctx: backend.replay(ctx, count))
            runner = hs.Runner([case], {}, backend, root / "evidence", require_all=True, argv=["recorded-replay"])
            self.assertEqual(runner.run([]), int(corrupt or failed_exit))
            self.assertEqual(len(backend.removed), 2)
            self.assertEqual(len(backend.started), 2)
            self.assertEqual(len(runner.record["cases"][0]["teardown"]), 3)
            if corrupt:
                self.assertIn("build read exact retained child bytes", runner.record["cases"][0]["error"])
            elif failed_exit:
                self.assertIn("parent build exited successfully", runner.record["cases"][0]["error"])
            else:
                self.assertGreater(runner.record["assertions"], 10)
                self.assertEqual(runner.record["cases"][0]["measurements"]["children"], count)

    def test_ci_registers_real_peer_exports_and_portable_replay(self):
        ci = (hs.ROOT / ".github/workflows/ci.yml").read_text()
        shell = (hs.ROOT / "crates/aq-server/tests/check-child-source-custody.sh").read_text()
        self.assertIn("python3 scripts/test-child-pin-replay.py", ci)
        self.assertIn("child_pin_replay.py", shell)
        self.assertIn("one_private_child_exports_exact_offline_replay", shell)
        self.assertIn("six_private_children_export_exact_offline_replay", shell)
        self.assertIn("delivered_mixed_child_restores_a_and_c_offline_under_independent_custody", shell)
        self.assertIn("six_children_keep_other_pins_while_delivered_mixed_child_restores_a_and_c_offline", shell)
        self.assertIn("--no-tests=fail", shell)


if __name__ == "__main__":
    unittest.main()
