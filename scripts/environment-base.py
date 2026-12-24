#!/usr/bin/env python3
"""Build and describe the AQ base template (spec 0017 section 6.4).

The base is the vendored aq-worker revision's sandbox OS (Debian Bookworm,
Git, the patched tmux, bubblewrap, the `runner` 10001 and `agent` 10002 users)
with that revision's `/opt/aq` runtime bundle (aq-worker, aq-session-host,
aq-git, the `aq` CLI, Node and the pinned harnesses) copied in. Project
environments are built on it, so the server needs its digest in
`[environment_base]` before `environment try` and `environment.build` work.

Nothing here is new packaging: the worker's own `scripts/package-sandbox.py`
renders the OS and runtime contexts from its committed `pins.json` and
harness catalog. This script only supplies the public inputs it reads, writes
the composing Dockerfile and renders the server's `[environment_base]` block.

  prepare --work DIR --server-checkout PATH   unpack the worker, fetch inputs, render contexts
  compose --os REF --runtime REF --output DIR   write the base's Dockerfile
  block --image REF --manifest PATH [...]       print the `[environment_base]` TOML block
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[1]
WORKER_ARCHIVE = ROOT / "vendor/aq-worker-source.tar.gz"
WORKER_SUM = ROOT / "vendor/worker-candidate.sha256"
WORKER_CANDIDATE = ROOT / "vendor/worker-candidate.json"
BASE_ID = "aq-base"
# Public inputs downloaded as published, and harness executables extracted
# from their pinned archives (the worker's install-harness.py rules).
DIRECT = ("git.tar.xz", "tmux.tar.gz", "aq-git", "gemini.tgz", "node.tar.xz")
EXTRACTED = ("codex", "claude", "opencode", "antigravity")
# The synthetic commit package-sandbox.py exports: fixed identity and dates
# give the same commit, so the same archive and build cache, for the same tree.
COMMIT_ENV = {
    "GIT_AUTHOR_NAME": "aq", "GIT_AUTHOR_EMAIL": "aq@localhost", "GIT_AUTHOR_DATE": "2000-01-01T00:00:00Z",
    "GIT_COMMITTER_NAME": "aq", "GIT_COMMITTER_EMAIL": "aq@localhost", "GIT_COMMITTER_DATE": "2000-01-01T00:00:00Z",
}
PINNED = re.compile(r"[a-z0-9][a-z0-9./:_-]*@sha256:[0-9a-f]{64}")
SHA = re.compile(r"[0-9a-f]{40}")
TOKEN = re.compile(r"[A-Za-z0-9][A-Za-z0-9._+-]{0,63}")
# What a base must hold (spec 0017 section 6.4); the worker's template
# finalize check plus the OS, the users' ids and a runnable bundle.
CHECK = (
    '. /etc/os-release && test "$ID:$VERSION_CODENAME" = debian:bookworm'
    ' && test "$(id -u runner)" = 10001 && test "$(id -u agent)" = 10002'
    " && command -v git >/dev/null && command -v tmux >/dev/null && command -v bwrap >/dev/null"
    " && git --version && tmux -V && bwrap --version"
    " && test -s /opt/aq/manifest.json && /opt/aq/bin/aq-worker --version && /opt/aq/bin/aq --version"
)


def digest(path):
    with open(path, "rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def pinned(reference, what):
    require(isinstance(reference, str) and PINNED.fullmatch(reference) is not None,
            f"{what} must be repo@sha256:<64 hex>, not {reference!r}")
    return reference


def unpack_worker(work, archive=WORKER_ARCHIVE, checksum=WORKER_SUM):
    """The verified vendored worker source as a one-commit Git repository."""
    expected = checksum.read_text().split()[0]
    require(digest(archive) == expected, "vendored aq-worker archive does not match worker-candidate.sha256")
    worker = work / "worker"
    worker.mkdir(parents=True)
    subprocess.run(["tar", "-xzf", str(archive), "-C", str(worker)], check=True)
    env = {**os.environ, **COMMIT_ENV}
    git = ["git", "-C", str(worker), "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"]
    subprocess.run([*git, "init", "--quiet"], check=True, env=env)
    # The archive holds tracked files only, so ignore rules must not drop any.
    subprocess.run([*git, "add", "--all", "--force", "."], check=True, env=env)
    subprocess.run([*git, "commit", "--quiet", "--no-verify", "-m", "aq-worker " + expected], check=True, env=env)
    return worker


def resolved_pins(worker):
    """The worker's pins.json with its harness references resolved from its catalog."""
    resolve = runpy.run_path(str(worker / "packaging/sandbox/catalog_pins.py"))["resolve"]
    pins = json.loads((worker / "packaging/sandbox/pins.json").read_text())
    catalog = json.loads((worker / "crates/aq-harness-catalog/harness-catalog.json").read_text())
    return resolve(pins, catalog)


def fetch(url, destination):
    require(url.startswith("https://"), f"public inputs are fetched over HTTPS only: {url}")
    with urlopen(url, timeout=600) as source, open(destination, "xb") as output:
        shutil.copyfileobj(source, output)


def extract_member(pin, archive, destination):
    """`pin`'s executable from its downloaded archive, both digests checked."""
    require(digest(archive) == pin["archive_sha256"], f"archive checksum mismatch: {destination.name}")
    with tarfile.open(archive, "r:*") as package:
        member = package.getmember(pin["archive_member"])
        require(member.isfile(), f"archive member is not a regular file: {destination.name}")
        with package.extractfile(member) as source, open(destination, "xb") as output:
            shutil.copyfileobj(source, output)
    if digest(destination) != pin["sha256"]:
        destination.unlink()
        raise ValueError(f"executable checksum mismatch: {destination.name}")
    destination.chmod(0o755)


def prepare_inputs(pins, inputs, download=fetch):
    """Every public input package-sandbox.py reads except `aqv2`, verified."""
    inputs.mkdir(parents=True, exist_ok=True)
    for name in DIRECT:
        pin = pins["inputs"][name]
        download(pin["url"], inputs / name)
        if digest(inputs / name) != pin["sha256"]:
            (inputs / name).unlink()
            raise ValueError(f"input checksum mismatch: {name}")
    for name in EXTRACTED:
        if name not in pins["inputs"]:
            continue
        pin = pins["inputs"][name]
        with tempfile.TemporaryDirectory(dir=inputs.parent) as stage:
            archive = Path(stage) / "archive"
            download(pin["url"], archive)
            extract_member(pin, archive, inputs / name)


def build_aqv2(worker, server_checkout, inputs, work):
    """`aq`: aq-server's static aqv2 at the worker's pinned commit, built and
    checked against its pin by the worker's own build-aqv2.sh."""
    out = work / "aqv2-build"
    subprocess.run([str(worker / "packaging/sandbox/build-aqv2.sh"), str(server_checkout), str(out)], check=True)
    shutil.copyfile(out / "aqv2", inputs / "aqv2")
    (inputs / "aqv2").chmod(0o755)


def prepare(work, server_checkout):
    require(not work.exists(), "the work directory must be fresh")
    worker = unpack_worker(work)
    pins = resolved_pins(worker)
    inputs = work / "inputs"
    prepare_inputs(pins, inputs)
    build_aqv2(worker, server_checkout, inputs, work)
    contexts = work / "contexts"
    packaged = subprocess.run(
        [sys.executable, "-I", str(worker / "scripts/package-sandbox.py"), "--revision", "HEAD",
         "--inputs", str(inputs), "--output", str(contexts)],
        check=True, stdout=subprocess.PIPE, text=True)
    candidate = json.loads(WORKER_CANDIDATE.read_text())
    return {
        "os_context": str(contexts / "os"),
        "runtime_context": str(contexts / "runtime"),
        "worker_revision": candidate["source_revision"],
        "worker_version": candidate["version"],
        "worker_archive_sha256": candidate["archive_sha256"],
        "package": json.loads(packaged.stdout),
    }


def dockerfile(os_image, runtime_image):
    """The base: the sandbox OS with the runtime bundle, as templates.md composes them."""
    pinned(os_image, "the sandbox OS image")
    pinned(runtime_image, "the sandbox runtime image")
    return "\n".join([
        "# The AQ base template (spec 0017 section 6.4), rendered by scripts/environment-base.py.",
        "FROM " + os_image,
        "COPY --from=" + runtime_image + " /opt/aq /opt/aq",
        "RUN " + json.dumps(["/bin/sh", "-ec", CHECK]),
        "LABEL org.opencontainers.image.title=\"aq-base\" "
        f"io.agent-q.sandbox-os=\"{os_image}\" io.agent-q.sandbox-runtime=\"{runtime_image}\"",
        "",
    ])


def compose(os_image, runtime_image, output):
    output.mkdir(parents=True)
    (output / "Dockerfile").write_text(dockerfile(os_image, runtime_image))


def harnesses(manifest):
    """`[{harness, version}]` of a default (not slim) schema-1 bundle manifest."""
    require(manifest.get("schema_version") == 1, "unsupported bundle manifest schema")
    require(manifest.get("runtime_variant", "default") == "default", "a slim bundle carries no harnesses")
    listed = manifest.get("harnesses")
    require(isinstance(listed, list) and listed, "the bundle manifest lists no harnesses")
    result = []
    for entry in listed:
        name, version = entry.get("name"), entry.get("version")
        require(isinstance(name, str) and TOKEN.fullmatch(name), f"invalid harness name {name!r}")
        require(isinstance(version, str) and TOKEN.fullmatch(version), f"invalid {name} version {version!r}")
        result.append({"harness": name, "version": version})
    require(len({h["harness"] for h in result}) == len(result), "a harness is listed twice")
    return result


def base(image, manifest, base_id=BASE_ID):
    """The server's `[environment_base]` (aq_environments::commands::Base)."""
    require(TOKEN.fullmatch(base_id) is not None, "invalid base id")
    return {"id": base_id, "image": pinned(image, "the base image"), "harnesses": harnesses(manifest)}


def toml_block(value, *, commit=None, os_image=None, runtime_image=None):
    lines = ["# AQ base template (spec 0017 section 6.4)"
             + (f", built by server-image.yml at {commit}" if commit else "") + ".",
             "# Add this table to the server's vault config.toml and restart the server",
             "# (docs/operations/environment-base.md)."]
    if os_image and runtime_image:
        lines += ["# Its parts, for a template builder's os_image and runtime_image:",
                  f"#   os_image      = {json.dumps(pinned(os_image, 'the sandbox OS image'))}",
                  f"#   runtime_image = {json.dumps(pinned(runtime_image, 'the sandbox runtime image'))}"]
    lines += ["[environment_base]",
              f"id = {json.dumps(value['id'])}",
              f"image = {json.dumps(value['image'])}",
              "harnesses = ["]
    lines += [f"  {{ harness = {json.dumps(h['harness'])}, version = {json.dumps(h['version'])} }},"
              for h in value["harnesses"]]
    lines += ["]", ""]
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    p = commands.add_parser("prepare")
    p.add_argument("--work", required=True, type=Path)
    p.add_argument("--server-checkout", required=True, type=Path)
    c = commands.add_parser("compose")
    c.add_argument("--os", required=True, dest="os_image")
    c.add_argument("--runtime", required=True, dest="runtime_image")
    c.add_argument("--output", required=True, type=Path)
    b = commands.add_parser("block")
    b.add_argument("--image", required=True)
    b.add_argument("--manifest", required=True, type=Path)
    b.add_argument("--id", default=BASE_ID)
    b.add_argument("--os", dest="os_image")
    b.add_argument("--runtime", dest="runtime_image")
    b.add_argument("--commit")
    b.add_argument("--json", type=Path, help="also write the block as JSON here")
    args = parser.parse_args(argv)
    if args.command == "prepare":
        print(json.dumps(prepare(args.work.resolve(), args.server_checkout.resolve()), sort_keys=True))
    elif args.command == "compose":
        compose(args.os_image, args.runtime_image, args.output)
    else:
        require(args.commit is None or SHA.fullmatch(args.commit), "invalid commit")
        value = base(args.image, json.loads(args.manifest.read_text()), args.id)
        if args.json:
            args.json.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
        print(toml_block(value, commit=args.commit, os_image=args.os_image, runtime_image=args.runtime_image), end="")


if __name__ == "__main__":
    try:
        main()
    except ValueError as error:
        sys.exit(f"environment-base: {error}")
