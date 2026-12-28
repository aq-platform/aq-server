#!/usr/bin/env python3
"""Replay authenticated child bundles under Docker (also portable to Docker Desktop).

The real-peer server tests produce --fixture-root/pins-{1,6}/replay.json. This
checks the exported bytes, read-only mounts and independent receivers. It is
not a run-native handoff, a Graph dependency or protected settlement result.
"""
import argparse
import io
import json
import os
from pathlib import Path, PurePosixPath
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

import handoff_scenarios as hs

IMAGE = "ubuntu@sha256:008173c23f95b170204355c12626cb5a965d779a7e1283b09e9cffbb1bf33ca3"


def literal(value):
    path = PurePosixPath(value)
    if not value or path.is_absolute() or str(path) != value or any(p in (".", "..", ".git") for p in path.parts):
        raise hs.ScenarioError(f"not a literal relative path: {value!r}")
    return value


def checked_file(root, name, digest):
    path = root / literal(name)
    if not path.resolve().is_relative_to(root.resolve()) or hs.sha256(path.read_bytes()) != digest:
        raise hs.ScenarioError(f"missing or corrupt replay bytes: {name}")
    return path


def load_fixture(root, count):
    document = json.loads((root / "replay.json").read_text())
    if document.get("schema_version") != 1 or document.get("provenance") != "authenticated-real-aq-git-custody":
        raise hs.ScenarioError("expected a real-peer custody replay, schema 1")
    parent, children = document["parent"], document["children"]
    if len(children) != count or count not in (1, 6):
        raise hs.ScenarioError("wrong child count")
    checked_file(root, parent["bundle"], parent["bundle_sha256"])
    seen_paths, projects, repositories = set(), set(), set()
    assets = 0
    for child in children:
        grant = child["grant"]
        link = grant["submodule_v1"]
        path = literal(link["path"])
        if any(path == p or path.startswith(p + "/") or p.startswith(path + "/") for p in seen_paths):
            raise hs.ScenarioError("duplicate or overlapping child paths")
        seen_paths.add(path)
        if (grant["project_id"] in projects or grant["repository_id"] in repositories
                or grant["repository_id"] == parent["repository_id"]):
            raise hs.ScenarioError("children must use distinct projects and repositories")
        projects.add(grant["project_id"])
        repositories.add(grant["repository_id"])
        if (grant["access"] != "read" or grant["binding_generation"] < 1
                or grant["checkout_head"] != link["gitlink_oid"]
                or grant["base"] != link["gitlink_oid"]
                or grant["checkout_head"] == child["current_main"]
                or link["parent_repository_id"] != parent["repository_id"]
                or link["parent_commit"] != parent["commit"]
                or link["modules_blob_oid"] != parent["modules_blob_oid"]):
            raise hs.ScenarioError("grant does not bind the exact original pin and parent")
        checked_file(root, child["bundle"], child["bundle_sha256"])
        for name in child["files"]:
            literal(name)
        if "asset" in child:
            assets += 1
            entry, lfs = child["asset"]["entry"], grant["lfs_v1"]
            data = checked_file(root, child["asset"]["file"], entry["sha256"]).read_bytes()
            if (len(data) != entry["size"] or entry["mode"] != "100644"
                    or data != hs.lfs_bytes() or entry["path"] != hs.LFS_PATH
                    or lfs["repository_id"] != grant["repository_id"]
                    or lfs["binding_generation"] != grant["binding_generation"]
                    or lfs["checkout_head"] != grant["checkout_head"]):
                raise hs.ScenarioError("asset inventory does not cover the exact child bytes")
        elif "lfs_v1" in grant:
            raise hs.ScenarioError("missing child asset")
    if assets != 1:
        raise hs.ScenarioError("mixed replay must contain exactly one canonical asset")
    return document


def receive(root, name, bundle, head):
    checkout = hs.init(root / name)
    hs.git(checkout, "bundle", "unbundle", str(bundle.resolve()))
    hs.git(checkout, "checkout", "--quiet", "--detach", head)
    if hs.git(checkout, "rev-parse", "HEAD") != head:
        raise hs.ScenarioError("bundle receiver substituted the pin")
    return checkout


def materialize(root, fixture, destination):
    """A cold receiver with no upstream, no original node store and no Git LFS cache."""
    parent = fixture["parent"]
    primary = receive(destination, "parent", root / parent["bundle"], parent["commit"])
    if hs.git(primary, "rev-parse", "HEAD:.gitmodules") != parent["modules_blob_oid"]:
        raise hs.ScenarioError("parent metadata changed")
    mounts, hashes = [], {}
    for i, child in enumerate(fixture["children"]):
        grant = child["grant"]
        path = grant["submodule_v1"]["path"]
        pin = grant["checkout_head"]
        expected = f"160000 {pin} 0\t{path}"
        if hs.git(primary, "ls-files", "--stage", "--", ":(literal)" + path) != expected:
            raise hs.ScenarioError("parent staged pin changed")
        checkout = receive(destination, f"child-{i}", root / child["bundle"], pin)
        for name, digest in child["files"].items():
            checked_file(checkout, name, digest)
            hashes[f"{path}/{name}"] = digest
        if "asset" in child:
            asset = child["asset"]
            entry = asset["entry"]
            pointer = checkout / entry["path"]
            if (pointer.read_bytes() != hs.lfs_pointer(hs.lfs_bytes())
                    or hs.git(checkout, "rev-parse", f"HEAD:{entry['path']}") != entry["blob_oid"]):
                raise hs.ScenarioError("Git blob is not the inventory's exact LFS pointer")
            pointer.write_bytes((root / asset["file"]).read_bytes())
            hashes[f"{path}/{entry['path']}"] = entry["sha256"]
        # Match the sandbox's expanded inputs: no child or parent .git is exposed.
        shutil.rmtree(checkout / ".git")
        mounts.append((path, checkout))
    work = destination / "work"
    shutil.copytree(primary, work, ignore=shutil.ignore_patterns(".git"))
    return primary, work, mounts, hashes


def build_script(hashes):
    script = ["set -eu", "cd /aq/work", "test ! -e .git", "mkdir -p out", ": > out/ready",
              "while test ! -f out/release; do sleep 0.1; done", ": > out/hashes.txt"]
    for name in sorted(hashes):
        quoted = shlex.quote(name)
        script.extend([f"sha256sum -- {quoted} >> out/hashes.txt",
                       f"if printf x > {quoted} 2>/dev/null; then exit 31; fi"])
    script += ["printf 'parent edit\\n' >> source", "grep VmHWM /proc/$$/status > out/shell-peak-rss.txt", "echo built"]
    return "\n".join(script)


def parent_outputs(archive, paths):
    """Inspect the Docker export, recording mounted content without importing it.

    Actual worker copy-back is qualified by the pinned worker's own tests;
    this replay only compares the parent outputs for the two archive shapes.
    """
    result, mounted = {}, []
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        for item in tar:
            name = item.name.removeprefix("/")
            if name == "work" or name == "work/":
                continue
            if not name.startswith("work/"):
                raise hs.ScenarioError("Docker export is not rooted at work/")
            name = name[len("work/"):].rstrip("/")
            literal(name)
            if any(name == p or name.startswith(p + "/") for p in paths):
                mounted.append(name)
            elif item.isfile():
                result[name] = tar.extractfile(item).read()
    return result, mounted


class DockerReplay:
    kind = "docker-child-bundle-replay"

    def __init__(self, root, image=IMAGE):
        self.root, self.image = Path(root), image
        self.commands, self.ids = [], {}

    def command(self, *args, binary=False):
        self.commands.append(list(args))
        result = subprocess.run(args, capture_output=True, check=True)
        return result.stdout if binary else result.stdout.decode().strip()

    def setup(self, defer):
        self.ids["runtime"] = self.command("docker", "version", "--format", "{{json .Server}}")
        self.ids["image"] = self.command("docker", "image", "inspect", self.image, "--format", "{{.Id}}")

    def identities(self):
        return {**self.ids, "commands": self.commands, "scope": "bundle and mount replay; no native settlement"}

    def diagnostics(self, case):
        return {"case": case, "commands": self.commands}

    def replay(self, ctx, count):
        root = self.root / f"pins-{count}"
        fixture = load_fixture(root, count)
        ctx.event("producer_runtime", identity=fixture.get("runtime"))
        temporary = tempfile.TemporaryDirectory(prefix="aq-child-replay-")
        ctx.defer("remove cold receivers", temporary.cleanup)
        receivers = []
        for i in range(2):
            dest = Path(temporary.name) / f"receiver-{i}"
            dest.mkdir()
            primary, work, mounts, hashes = materialize(root, fixture, dest)
            name = "aq-child-replay-" + uuid.uuid4().hex
            ctx.defer("remove " + name, lambda n=name: self.command("docker", "rm", "-f", n))
            args = ["docker", "create", "--pull=never", "--name", name, "--network=none", "--cap-drop=ALL",
                    "--security-opt=no-new-privileges", "--memory=128m", "--entrypoint=/bin/sh",
                    "--user", f"{os.getuid()}:{os.getgid()}",
                    "--mount", f"type=bind,src={work},dst=/aq/work"]
            for path, checkout in mounts:
                args += ["--mount", f"type=bind,src={checkout},dst=/aq/work/{path},readonly"]
            args += [self.image, "-c", build_script(hashes)]
            self.command(*args)
            inspected = json.loads(self.command("docker", "inspect", "--format", "{{json .Mounts}}", name))
            for path, checkout in mounts:
                mount = next(m for m in inspected if m["Destination"] == f"/aq/work/{path}")
                ctx.equal(mount["RW"], False, "Docker enforces the child read-only mount")
                ctx.equal(mount["Source"], str(checkout.resolve()), "each receiver has its own expanded input")
            receivers.append((name, primary, work, mounts, hashes))
            ctx.event("cold_receiver", receiver=i, parent=fixture["parent"], mounts=inspected)
        ctx.check(receivers[0][1] != receivers[1][1], "independent concurrent checkouts")
        # Both builds must be alive together, rather than merely having two
        # stopped containers. Release the shared phase only after both have
        # reached their per-receiver barrier; all inputs and outputs stay local
        # to each receiver. A startup failure is bounded and teardown still runs.
        for name, *_ in receivers:
            self.command("docker", "start", name)
        deadline = time.monotonic() + 30
        while not all((work / "out/ready").is_file() for _, _, work, _, _ in receivers):
            if time.monotonic() >= deadline:
                raise hs.ScenarioError("both builds did not reach the concurrent start barrier")
            time.sleep(0.1)
        for name, *_ in receivers:
            ctx.equal(self.command("docker", "inspect", "--format", "{{.State.Running}}", name),
                      "true", "both builds run concurrently before release")
        ctx.event("concurrent_builds_ready", containers=[r[0] for r in receivers])
        for _, _, work, _, _ in receivers:
            (work / "out/release").touch()
        for i, (name, primary, work, mounts, hashes) in enumerate(receivers):
            ctx.equal(self.command("docker", "wait", name), "0", "parent build exited successfully")
            ctx.check("built" in self.command("docker", "logs", name), "parent build completed")
            archive = self.command("docker", "cp", name + ":/aq/work", "-", binary=True)
            outputs, mounted = parent_outputs(archive, [p for p, _ in mounts])
            expected = "".join(f"{digest}  {path}\n" for path, digest in sorted(hashes.items()))
            ctx.equal(outputs["out/hashes.txt"].decode(), expected, "build read exact retained child bytes")
            ctx.equal(outputs["source"], b"actual source bytes\nparent edit\n", "only parent source edited")
            ctx.equal(outputs[".gitmodules"], (primary / ".gitmodules").read_bytes(), "exported metadata unchanged")
            ctx.check(bool(outputs["out/shell-peak-rss.txt"]), "record shell peak RSS")
            for child in fixture["children"]:
                grant = child["grant"]
                path = grant["submodule_v1"]["path"]
                ctx.equal(hs.git(primary, "ls-files", "--stage", "--", ":(literal)" + path),
                          f"160000 {grant['checkout_head']} 0\t{path}", "original staged pin unchanged")
            ctx.equal(hs.git(primary, "rev-parse", "HEAD:.gitmodules"), fixture["parent"]["modules_blob_oid"],
                      "metadata unchanged")
            ctx.event("container_export", receiver=i, mounted_entries=mounted, parent_files=sorted(outputs),
                      archive_sha256=hs.sha256(archive))
            ctx.measure(f"receiver_{i}_shell_peak_rss", outputs["out/shell-peak-rss.txt"].decode().strip())
            ctx.measure(f"receiver_{i}_store_bytes", sum(p.stat().st_size for p in primary.parent.rglob("*") if p.is_file()))
            if i == 0:
                # Remove the first receiver's inputs while the other container
                # still exists, proving it does not borrow that receiver's store.
                shutil.rmtree(primary.parent)
        ctx.measure("children", count)
        ctx.measure("settlements", "not exercised by bundle replay")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture-root", type=Path, required=True)
    parser.add_argument("--evidence-dir", type=Path, required=True)
    parser.add_argument("--case", action="append", default=[])
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args(argv)
    backend = DockerReplay(args.fixture_root)
    cases = [hs.Case(f"pins-{n}", lambda ctx, count=n: backend.replay(ctx, count), fixtures=(f"pins-{n}",)) for n in (1, 6)]

    def check(count):
        try:
            load_fixture(args.fixture_root / f"pins-{count}", count)
        except (OSError, ValueError, KeyError, hs.ScenarioError) as error:
            return str(error)
        return None

    fixtures = {f"pins-{n}": hs.Fixture(f"pins-{n}", lambda count=n: check(count)) for n in (1, 6)}
    runner = hs.Runner(cases, fixtures, backend, args.evidence_dir, require_all=args.require_all,
                       argv=[sys.executable, __file__, *(sys.argv[1:] if argv is None else argv)])
    status = runner.run(args.case)
    print(f"child bundle replay: {runner.record['outcome']}; evidence: {args.evidence_dir}")
    if status:
        print(runner.record.get("error", "failed"), file=sys.stderr)
    return status


if __name__ == "__main__":
    sys.exit(main())
