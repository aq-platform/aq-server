#!/usr/bin/env python3
"""CI-only managed checkpoint test runtime: verify inputs, build, launch, probe, clean up.

  inputs [--extract DIR]   verify vendor/worker-candidate.json, the archive digest,
                           its embedded commit, the fixture members and the
                           Dockerfile.worker pins; optionally extract the fixture
  fixture-tests            run the eight AgentAndPublication tests from a fresh
                           verified extraction; with --aq-git (or
                           AQ_CHECKPOINT_TEST_GIT) CentralBootstrap must pass too
  build                    build the checkpoint-runtime and checkpoint-template
                           targets of Dockerfile.worker and print their image IDs
  ci                       hosted CI: inputs, build, load the template on the
                           dedicated rootless sandbox daemon (AQ_SANDBOX_SOCKET),
                           launch it, launch the runtime as the socket owner and
                           run its probe (companions, native prerequisites and the
                           fixture tests with the pinned aq-git), then remove
                           every image and container it created

Evidence goes to AQ_CHECKPOINT_EVIDENCE_DIR (ci). See
docs/operations/checkpoint-runtime.md. No credentials, provider or aq-server.
"""
import argparse
from datetime import datetime, timezone
import gzip
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
CANDIDATE = "vendor/worker-candidate.json"
SHA_FILE = "vendor/worker-candidate.sha256"
ARCHIVE = "vendor/aq-worker-source.tar.gz"
DOCKERFILE = "Dockerfile.worker"
QUALIFICATION = "tools/qualification/"
PATCH = "packaging/tmux/tmux-3.4-vs16-padding.patch"
PINS = "packaging/native-runtime/pins.json"
REQUIRED_MEMBERS = (
    QUALIFICATION + "qualify-managed-checkpoints.py",
    QUALIFICATION + "managed_checkpoint_agent.py",
    QUALIFICATION + "tests/test_managed_checkpoints.py",
    "docs/operations/managed-checkpoint-qualification.md",
    "packaging/native-runtime/Dockerfile",
    PINS,
    PATCH,
)
# Exactly the files Dockerfile.worker copies from its context (test-checkpoint-runtime.py checks it).
CONTEXT_FILES = (
    DOCKERFILE, ARCHIVE, SHA_FILE, CANDIDATE, "vendor/git-candidate.json",
    "vendor/aq-git-0.2.0/git-2.56.0.tar.xz", "scripts/worker-init-volumes.sh",
<<<<<<< HEAD
    "scripts/checkpoint-runtime-probe.py",
=======
    "scripts/checkpoint-runtime-probe.py", "scripts/handoff-fixture-agent.py",
    "vendor/worker-native-sources.sha256",
>>>>>>> refs/remotes/central/main
)
TARGETS = ("checkpoint-runtime", "checkpoint-template")
# Product targets this preflight must leave untouched.
PRODUCT_TARGETS = ("build", "synthetic-build", "worker-base", "worker", "synthetic-runtime")
IDENTITY = "/usr/share/agent-q/checkpoint-runtime.json"
PROBE = "/usr/local/lib/aq-checkpoint-runtime-probe.py"
SANDBOX_MOUNT = "/run/aq-sandbox"
TEMPLATE_CHECK = (
    'set -eu; test "$(/opt/aq/bin/claude --version)" = "2.1.318 (deterministic AQ qualification fixture)"; '
    "test -x /usr/bin/python3; /usr/bin/python3 --version; curl --version | head -n 1; "
    'bash --version | head -n 1; test "$(tmux -V)" = "tmux 3.4"; cat /usr/share/aq-sandbox/checkpoint-template.sha256'
)
HEX40 = re.compile("[0-9a-f]{40}")
HEX64 = re.compile("[0-9a-f]{64}")
IMAGE_ID = re.compile("sha256:[0-9a-f]{64}")


class InputError(RuntimeError):
    pass


def require(condition, message):
    if not condition:
        raise InputError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def utc():
    return datetime.now(timezone.utc).isoformat()


def probe_module():
    spec = importlib.util.spec_from_file_location("checkpoint_runtime_probe", ROOT / "scripts/checkpoint-runtime-probe.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def read(root, name):
    path = root / name
    try:
        return path.read_bytes()
    except FileNotFoundError:
        raise InputError(f"missing artifact: {name}") from None


def stage(dockerfile, name):
    """The text of one Dockerfile stage, from its FROM line to the next."""
    match = re.search(rf"^FROM [^\n]* AS {re.escape(name)}\n(.*?)(?=^FROM |\Z)", dockerfile, re.M | re.S)
    require(match, f"{DOCKERFILE} has no {name} stage")
    return match[0]


def verify_dockerfile(text, pins, patch_sha):
    """The checkpoint stages pin what the verified worker source pins, and come after every product target."""
    tmux = pins["inputs"]["tmux-3.4.tar.gz"]
    stages = {name: stage(text, name) for name in ("checkpoint-inputs", "checkpoint-tmux", "checkpoint-build",
                                                   *TARGETS)}
    require(f"'{tmux['url']}'" in stages["checkpoint-tmux"]
            and f"echo '{tmux['sha256']}  /tmp/tmux.tar.gz'" in stages["checkpoint-tmux"],
            f"{DOCKERFILE}: checkpoint tmux source differs from the worker source pin")
    for name in ("checkpoint-inputs", "checkpoint-tmux"):
        require(f"echo '{patch_sha}  " in stages[name], f"{DOCKERFILE}: {name} tmux patch digest differs from the pin")
    # Not `--features aq-worker/project_environments`: aq-worker's self dev-dependency takes that
    # name, so Cargo enables nothing and the agent channel records no checkpoint (404).
    require("-p aq-worker --bin aq-worker --features project_environments" in stages["checkpoint-build"]
            and all(f"--bin {b}" in stages["checkpoint-build"] for b in ("aq-worker", "aq-session-host", "aq-agent")),
            f"{DOCKERFILE}: checkpoint-build differs from the native runtime's worker build")
    require(stages["checkpoint-runtime"].startswith("FROM worker-base AS checkpoint-runtime"),
            f"{DOCKERFILE}: checkpoint-runtime must extend worker-base")
    first = min(text.index(stage(text, name)) for name in ("checkpoint-inputs", "checkpoint-tmux"))
    require(all(text.index(stage(text, name)) < first for name in PRODUCT_TARGETS),
            f"{DOCKERFILE}: checkpoint stages must follow every product target")
    return {"tmux_url": tmux["url"], "tmux_sha256": tmux["sha256"], "patch_sha256": patch_sha}


def verify_inputs(root=ROOT):
    """Refuse a missing, mismatched or incomplete pinned worker source before anything is built."""
    root = Path(root)
    try:
        candidate = json.loads(read(root, CANDIDATE))
    except json.JSONDecodeError as error:
        raise InputError(f"{CANDIDATE}: invalid JSON: {error}") from None
    revision, expected = candidate.get("source_revision"), candidate.get("archive_sha256")
    require(isinstance(revision, str) and HEX40.fullmatch(revision), f"{CANDIDATE}: source_revision is not a full SHA-1")
    require(isinstance(expected, str) and HEX64.fullmatch(expected), f"{CANDIDATE}: archive_sha256 is not SHA-256")
    require(candidate.get("archive") == Path(ARCHIVE).name, f"{CANDIDATE}: names another archive")
    line = read(root, SHA_FILE).decode().strip()
    require(line == f"{expected}  {Path(ARCHIVE).name}",
            f"{SHA_FILE} disagrees with {CANDIDATE} archive_sha256")
    archive = read(root, ARCHIVE)
    actual = sha(archive)
    require(actual == expected, f"bad input hash: {ARCHIVE} is {actual}, {CANDIDATE} pins {expected}")
    members = {}
    try:
        with tarfile.open(fileobj=io.BytesIO(gzip.decompress(archive))) as tar:
            require(tar.pax_headers.get("comment") == revision,
                    f"{ARCHIVE}: embedded commit {tar.pax_headers.get('comment')!r} is not {revision}")
            for name in REQUIRED_MEMBERS:
                try:
                    member = tar.getmember(name)
                except KeyError:
                    raise InputError(f"missing artifact: {ARCHIVE} lacks {name}") from None
                require(member.isfile(), f"{ARCHIVE}: {name} is not a regular file")
                members[name] = tar.extractfile(member).read()
    except (OSError, EOFError, tarfile.TarError) as error:
        raise InputError(f"{ARCHIVE}: unreadable archive: {error}") from None
    pins = json.loads(members[PINS])
    patch_sha = sha(members[PATCH])
    require(pins.get("patches", {}).get(Path(PATCH).name, {}).get("sha256") == patch_sha,
            f"{ARCHIVE}: tmux patch differs from its own pins.json")
    dockerfile = verify_dockerfile(read(root, DOCKERFILE).decode(), pins, patch_sha)
    for name in CONTEXT_FILES:
        require((root / name).is_file(), f"missing artifact: build input {name}")
    return {
        "source_revision": revision, "version": candidate.get("version"), "archive_sha256": actual,
        "members": {name: sha(data) for name, data in sorted(members.items())},
        "dockerfile": dockerfile,
        "aq_git": {key: pins["inputs"]["aq-git-source.tar.gz"][key] for key in ("version", "source_revision", "sha256")},
    }


def extract_fixture(root, destination):
    """Extract only the fixture from the verified archive into a new directory."""
    verify_inputs(root)
    destination = Path(destination)
    destination.mkdir(parents=True, exist_ok=False)
    with tarfile.open(fileobj=io.BytesIO(gzip.decompress(read(Path(root), ARCHIVE)))) as tar:
        chosen = []
        for member in tar.getmembers():
            if not member.name.startswith(QUALIFICATION):
                continue
            parts = Path(member.name).parts
            require(not Path(member.name).is_absolute() and ".." not in parts
                    and (member.isfile() or member.isdir()), f"unsafe archive member {member.name}")
            chosen.append(member)
        # Members are checked above; the data filter (Python 3.11.4+) is defence in depth.
        safe = {"filter": "data"} if hasattr(tarfile, "data_filter") else {}
        tar.extractall(destination, members=chosen, **safe)
    return destination / QUALIFICATION


def fixture_tests(root=ROOT, aq_git=None, require_central=False):
    with tempfile.TemporaryDirectory(prefix="aq-checkpoint-fixture-") as directory:
        qualification = extract_fixture(root, Path(directory) / "source")
        probe = probe_module()
        try:
            return probe.fixture_tests(qualification, aq_git, require_central)
        except probe.ProbeError as error:
            raise InputError(str(error)) from None


class Session:
    """Runs docker commands, keeps the evidence and removes everything it created."""

    def __init__(self, evidence_dir):
        self.evidence_dir = Path(evidence_dir)
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        self.name = "aq-checkpoint-" + uuid.uuid4().hex[:12]
        self.commands = []
        self.host_images = []
        self.sandbox_images = []
        self.containers = []
        self.socket = None

    def run(self, argv, *, label, check=True, timeout=None, stdin=None):
        started = utc()
        result = subprocess.run(argv, cwd=ROOT, stdin=stdin, capture_output=True, text=True, timeout=timeout)
        output = result.stdout + result.stderr
        (self.evidence_dir / f"{label}.log").write_text(output)
        self.commands.append({"label": label, "command": argv, "exit_code": result.returncode,
                              "started_at": started, "finished_at": utc()})
        if check and result.returncode:
            print("\n".join(output.splitlines()[-40:]), file=sys.stderr)
            raise InputError(f"{label} failed with exit {result.returncode} (log {label}.log)")
        return result.stdout

    def sandbox(self, *args):
        return ["docker", "--host", "unix://" + self.socket, *args]

    def remove_sandbox_containers(self):
        """Remove agents left for re-adoption by a stopped worker, before removing images.

        The loaded template tags belong to this session. Restrict removal to their
        containers, including stopped ones; never prune the host or another template.
        A concurrent --rm or an in-progress Podman removal can make rm fail, so the
        next inventory, rather than rm's exit code, determines whether to retry.
        """
        for attempt in range(4):
            left = set()
            for index, image in enumerate(self.sandbox_images):
                left.update(self.run(self.sandbox("ps", "-aq", "--filter", "ancestor=" + image),
                                     label=f"cleanup-owned-{attempt}-{index}").split())
            if not left or attempt == 3:
                break
            for container in sorted(left):
                self.run(self.sandbox("rm", "-f", container),
                         label=f"cleanup-sandbox-container-{container}-{attempt}", check=False)
            time.sleep(1)

    def cleanup(self):
        report = {}
        for container in self.containers:
            self.run(["docker", "rm", "-f", container], label="cleanup-container", check=False)
        if self.socket:
            try:
                self.remove_sandbox_containers()
                left = self.run(self.sandbox("ps", "-aq"), label="cleanup-sandbox-containers").split()
                report["sandbox_containers_remaining"] = len(left)
                report["sandbox_container_ids_remaining"] = left
            except (InputError, OSError, subprocess.SubprocessError) as error:
                report["sandbox_cleanup_error"] = str(error)
            for image in self.sandbox_images:
                self.run(self.sandbox("rmi", "-f", image), label="cleanup-sandbox-image", check=False)
        for image in self.host_images:
            self.run(["docker", "rmi", "-f", image], label="cleanup-host-image", check=False)
        report["removed"] = {"containers": self.containers, "sandbox_images": self.sandbox_images,
                             "host_images": self.host_images}
        return report


def require_docker():
    require(shutil.which("docker"), "docker CLI not found: the checkpoint runtime build needs Docker with BuildKit")


def build_args(inputs):
    profile = os.environ.get("AQ_IMAGE_CARGO_PROFILE", "ci-image")
    return ["--build-arg", "AQ_SOURCE_REVISION=" + inputs["source_revision"],
            "--build-arg", "AQ_WORKER_ARCHIVE_SHA256=" + inputs["archive_sha256"],
            "--build-arg", "AQ_VERSION=" + str(inputs["version"]),
            "--build-arg", "CARGO_PROFILE=" + profile]


def snapshot(destination):
    """A build context of exactly the files Dockerfile.worker copies."""
    for name in CONTEXT_FILES:
        target = destination / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / name, target)
    (destination / ".dockerignore").write_text("")
    return destination


def build(session, inputs, context):
    images = {}
    for target in TARGETS:
        tag = f"{session.name}-{target}:candidate"
        session.host_images.append(tag)
        session.run(["docker", "build", "-f", str(context / DOCKERFILE), "--target", target, *build_args(inputs),
                     "-t", tag, str(context)], label="build-" + target)
        image = session.run(["docker", "image", "inspect", "--format", "{{.Id}}", tag],
                            label="inspect-" + target).strip()
        require(IMAGE_ID.fullmatch(image), f"{target}: unexpected image ID {image!r}")
        images[target] = image
    return images


def sandbox_socket():
    path = os.environ.get("AQ_SANDBOX_SOCKET")
    require(path, "AQ_SANDBOX_SOCKET is unset: start the dedicated rootless daemon (scripts/ci-sandbox-socket)")
    probe = probe_module()
    try:
        return probe.sandbox_prerequisites(path)
    except probe.ProbeError as error:
        raise InputError(str(error)) from None


def saved_config_digest(archive):
    """The config digest of the single image in a `docker save` archive.

    Podman names a loaded image by this digest. The build daemon's own image ID
    is the manifest or index digest when it uses the containerd image store, so
    the two IDs differ for the same image; the config digest is the identity
    both daemons share.
    """
    try:
        with tarfile.open(archive) as tar:
            manifest = json.load(tar.extractfile("manifest.json"))
            require(isinstance(manifest, list) and len(manifest) == 1,
                    f"saved template holds {len(manifest) if isinstance(manifest, list) else 'no'} images, not one")
            name = manifest[0].get("Config")
            require(isinstance(name, str), "saved template manifest names no config")
            member = tar.getmember(name)
            require(member.isfile(), f"saved template config {name} is not a regular file")
            digest = sha(tar.extractfile(member).read())
    except (OSError, KeyError, ValueError, tarfile.TarError) as error:
        raise InputError(f"unreadable saved template archive: {error}") from None
    named = re.search(r"([0-9a-f]{64})(?:\.json)?$", name)
    require(named is None or named[1] == digest,
            f"saved template config {name} does not hash to its name (sha256:{digest})")
    return "sha256:" + digest


def transfer_template(session, tag, image):
    """Copy the template to the dedicated sandbox daemon; it must arrive as the image that was saved.

    Returns the template's identities: the build daemon's image ID, the saved
    config digest and the sandbox daemon's image ID, which must equal the config digest.
    """
    with tempfile.TemporaryDirectory(prefix="aq-checkpoint-template-") as directory:
        archive = Path(directory) / "template.tar"
        session.run(["docker", "save", "-o", str(archive), tag], label="save-template")
        config = saved_config_digest(archive)
        session.sandbox_images.append(tag)
        session.run(session.sandbox("load", "-i", str(archive)), label="load-template")
    found = session.run(session.sandbox("image", "inspect", "--format", "{{.Id}}", tag),
                        label="inspect-sandbox-template").strip()
    found = "sha256:" + found.removeprefix("sha256:")
    require(found == config, f"the sandbox daemon holds another template image: {found}, "
                             f"the saved {image} has config {config}")
    return {"host_image_id": image, "config_digest": config, "sandbox_image_id": found}


def last_json(output, what):
    for line in reversed(output.strip().splitlines()):
        if line.startswith("{"):
            return json.loads(line)
    raise InputError(f"{what} printed no JSON result")


def ci(evidence_dir):
    session = Session(evidence_dir)
    record = {"schema_version": 1, "kind": "aq.checkpoint-runtime.ci", "started_at": utc(),
              "scope": "hosted CI runtime preflight; no aq-server, provider or second node",
              "commands": session.commands, "status": "failed"}
    try:
        require_docker()
        inputs = verify_inputs()
        record["inputs"] = inputs
        sandbox = sandbox_socket()
        session.socket = sandbox["socket"]
        record["sandbox"] = sandbox
        with tempfile.TemporaryDirectory(prefix="aq-checkpoint-context-") as directory:
            images = build(session, inputs, snapshot(Path(directory)))
        record["images"] = images
        identity = json.loads(session.run(["docker", "run", "--rm", "--network", "none", "--entrypoint", "cat",
                                           images["checkpoint-runtime"], IDENTITY], label="runtime-identity"))
        require(identity["worker"] == {"source_revision": inputs["source_revision"], "version": inputs["version"],
                                       "archive_sha256": inputs["archive_sha256"]},
                "runtime identity names another worker candidate")
        record["identity"] = identity
        template_tag = session.host_images[TARGETS.index("checkpoint-template")]
        template = transfer_template(session, template_tag, images["checkpoint-template"])
        record["sandbox_template"] = template
        record["template_launch"] = session.run(
            session.sandbox("run", "--rm", "--network", "none", "--entrypoint", "/bin/sh",
                            template_tag, "-c", TEMPLATE_CHECK),
            label="template-launch", timeout=300).strip().splitlines()
        owner = os.stat(session.socket)
        container = session.name + "-probe"
        session.containers.append(container)
        output = session.run([
            "docker", "run", "--rm", "--name", container, "--network", "none", "--read-only",
            "--tmpfs", "/tmp:rw,exec,mode=1777", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--user", f"{owner.st_uid}:{owner.st_gid}", "--env", "HOME=/tmp",
            "--volume", f"{os.path.dirname(session.socket)}:{SANDBOX_MOUNT}",
            "--entrypoint", "python3", images["checkpoint-runtime"], "-I", "-B", PROBE, "check",
            "--sandbox-socket", f"{SANDBOX_MOUNT}/{os.path.basename(session.socket)}",
            "--template", template["sandbox_image_id"]], label="runtime-probe", check=False, timeout=1800)
        probe = last_json(output, "runtime probe")
        record["probe"] = probe
        require(session.commands[-1]["exit_code"] == 0 and probe.get("status") == "passed",
                f"runtime probe failed: {probe.get('error', 'see runtime-probe.log')}")
        record["status"] = "passed"
        return record
    except InputError as error:
        record["error"] = str(error)
        raise
    finally:
        record["cleanup"] = session.cleanup()
        record["finished_at"] = utc()
        (session.evidence_dir / "checkpoint-runtime.json").write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    inputs = sub.add_parser("inputs")
    inputs.add_argument("--extract", type=Path)
    tests = sub.add_parser("fixture-tests")
    tests.add_argument("--aq-git", type=Path, default=os.environ.get("AQ_CHECKPOINT_TEST_GIT") or None)
    tests.add_argument("--require-central", action="store_true")
    sub.add_parser("build")
    sub.add_parser("ci")
    args = parser.parse_args(argv)
    try:
        if args.command == "inputs":
            result = verify_inputs()
            if args.extract:
                result["extracted"] = str(extract_fixture(ROOT, args.extract))
        elif args.command == "fixture-tests":
            result = fixture_tests(ROOT, args.aq_git, args.require_central)
        elif args.command == "build":
            require_docker()
            verified = verify_inputs()
            session = Session(tempfile.mkdtemp(prefix="aq-checkpoint-build-"))
            with tempfile.TemporaryDirectory(prefix="aq-checkpoint-context-") as directory:
                result = {"inputs": verified, "images": build(session, verified, snapshot(Path(directory)))}
        else:
            evidence = os.environ.get("AQ_CHECKPOINT_EVIDENCE_DIR") or tempfile.mkdtemp(prefix="aq-checkpoint-evidence-")
            result = ci(evidence)
            result = {"status": result["status"], "images": result["images"],
                      "sandbox_template": result["sandbox_template"], "evidence": evidence}
    except InputError as error:
        print(f"checkpoint runtime: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
