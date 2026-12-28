#!/usr/bin/env python3
"""Probe of the CI-only managed checkpoint test runtime (Dockerfile.worker
target `checkpoint-runtime`, docs/operations/checkpoint-runtime.md).

  record          build time: verify the installed programs and write their
                  identities to /usr/share/agent-q/checkpoint-runtime.json
  check           run time, as the dedicated sandbox socket's owner: require the
                  recorded identities, the companion programs, the native execution
                  prerequisites and the template on the sandbox daemon, then run the
                  managed checkpoint fixture tests with the pinned aq-git
  fixture-tests   only the fixture tests, from any verified extraction

Standard library only: it runs inside the image and on a CI host. It grants no
runtime, provider or publication qualification.
"""
import argparse
from dataclasses import dataclass, field
import hashlib
import http.client
import importlib.util
import json
import os
from pathlib import Path
import re
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unittest

SCHEMA_VERSION = 1
KIND = "aq.checkpoint-runtime.identity"
API = "/v1.41"
MAIN_SOCKETS = ("/var/run/docker.sock", "/run/docker.sock")
TEST_MODULE = "tests/test_managed_checkpoints.py"
FIXTURE_FILES = ("qualify-managed-checkpoints.py", "managed_checkpoint_agent.py", TEST_MODULE)
AGENT_TESTS = tuple(f"AgentAndPublication.{name}" for name in (
    "test_binary_metadata_revision_and_run_configuration_checks",
    "test_channel_calls_follow_red_then_green_and_fresh_fetch_proves_both",
    "test_check_is_run_on_fetched_tree_even_when_receipts_claim_red",
    "test_missing_channel_evidence_or_retention_refuses",
    "test_missing_publication_refuses",
    "test_pre_stop_capture_or_extra_commit_refuses",
    "test_squashed_history_refuses_even_with_passing_tip",
    "test_unchanged_retry_mismatch_and_mode_cross_checks_refuse",
))
CENTRAL_TESTS = ("CentralBootstrap.test_real_aq_git_retains_seed",)
TEMPLATE_AGENT_VERSION = "2.1.318 (deterministic AQ qualification fixture)"
RUNTIME_PATH = "/opt/aq-git-runtime/bin:/usr/local/bin:/usr/bin:/bin"
VS16_ROW = "⚠️X"


class ProbeError(RuntimeError):
    pass


def require(condition, message):
    if not condition:
        raise ProbeError(message)


@dataclass(frozen=True)
class Layout:
    """Installed paths. Tests substitute a disposable layout."""
    programs: dict = field(default_factory=lambda: {
        "aq-worker": "/usr/local/bin/aq-worker",
        "aq-session-host": "/usr/local/bin/aq-session-host",
        "aq-agent": "/usr/local/bin/aq-agent",
        "aq-git": "/usr/local/bin/aq-git",
        "tmux": "/usr/local/bin/tmux",
        "git": "/opt/aq-git-runtime/bin/git",
        "git-lfs": "/opt/aq-git-runtime/bin/git-lfs",
        "python3": "/usr/bin/python3",
        "curl": "/usr/bin/curl",
        "tini": "/usr/bin/tini",
        "bash": "/bin/bash",
    })
    fixture: Path = Path("/opt/aq-checkpoint/qualification")
    metadata: Path = Path("/usr/share/agent-q")

    @property
    def identity(self):
        return self.metadata / "checkpoint-runtime.json"


def digest(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def read_json(path, what):
    try:
        return json.loads(Path(path).read_text())
    except FileNotFoundError:
        raise ProbeError(f"missing artifact: {what} ({path})") from None
    except json.JSONDecodeError as error:
        raise ProbeError(f"invalid JSON in {what}: {error}") from None


def program_rows(layout):
    rows = []
    for name, path in layout.programs.items():
        try:
            real = Path(path).resolve(strict=True)
        except FileNotFoundError:
            raise ProbeError(f"missing artifact: program {name} ({path})") from None
        info = real.stat()
        require(stat.S_ISREG(info.st_mode) and info.st_mode & 0o111 and not info.st_mode & 0o022,
                f"{name}: not a safe installed executable ({real})")
        rows.append({"name": name, "path": path, "resolved": str(real), "sha256": digest(real),
                     "bytes": info.st_size})
    return rows


def fixture_rows(layout):
    rows = {}
    for name in FIXTURE_FILES:
        path = layout.fixture / name
        require(path.is_file(), f"missing artifact: fixture {name} ({path})")
        rows[name] = digest(path)
    return rows


def identities(layout):
    """Everything that identifies the installation, read from the files themselves."""
    candidate = read_json(layout.metadata / "worker-candidate.json", "worker candidate")
    attestation = read_json(layout.metadata / "aq-git-build.json", "aq-git build attestation")
    git_candidate = read_json(layout.metadata / "git-candidate.json", "aq-git candidate")
    pins = read_json(layout.metadata / "checkpoint-native-pins.json", "worker native pins")
    patch = layout.metadata / "checkpoint-tmux.patch"
    require(patch.is_file(), f"missing artifact: tmux patch ({patch})")
    programs = program_rows(layout)
    by_name = {row["name"]: row for row in programs}
    require(by_name["aq-git"]["sha256"] == attestation.get("binary_sha256"),
            "aq-git differs from its build attestation")
    require(attestation.get("source_revision") == git_candidate.get("source_revision"),
            "aq-git attestation names another source revision")
    patch_pin = pins.get("patches", {}).get("tmux-3.4-vs16-padding.patch", {})
    require(digest(patch) == patch_pin.get("sha256"), "tmux patch differs from the worker source pin")
    return {
        "schema_version": SCHEMA_VERSION, "kind": KIND,
        "worker": {key: candidate.get(key) for key in ("source_revision", "version", "archive_sha256")},
        "aq_git": {key: attestation.get(key) for key in
                   ("version", "source_revision", "archive_sha256", "binary_sha256", "builder", "rustc")},
        "git": {"version": git_candidate["git"]["version"], "source_sha256": git_candidate["git"]["sha256"]},
        "git_lfs": {"version": git_candidate["git_lfs"]["version"],
                    "release_sha256": git_candidate["git_lfs"]["sha256"]},
        "tmux": {"version": "3.4", "source_sha256": pins["inputs"]["tmux-3.4.tar.gz"]["sha256"],
                 "patch_sha256": patch_pin["sha256"]},
        "programs": programs,
        "fixture": {"path": str(layout.fixture), "files": fixture_rows(layout),
                    "template_agent": "managed_checkpoint_agent.py"},
    }


def command(argv, env, *, code=0, expect=None, timeout=60, cwd=None):
    try:
        result = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    except FileNotFoundError:
        raise ProbeError(f"missing artifact: {argv[0]}") from None
    output = (result.stdout + result.stderr).strip()
    require(result.returncode == code,
            f"{' '.join(map(str, argv[:3]))}: exit {result.returncode}, expected {code}: {output[-600:]}")
    if expect is not None:
        require(expect in output, f"{' '.join(map(str, argv[:3]))}: output lacks {expect!r}")
    return output


def versions(layout, identity, env):
    """Each program reports the pinned version; refuse a substituted build."""
    p = layout.programs
    worker = identity["worker"]
    observed = {
        "aq-worker": command([p["aq-worker"], "--version"], env),
        "aq-agent": command([p["aq-agent"], "--version"], env),
        "aq-git": command([p["aq-git"], "--version"], env),
        "tmux": command([p["tmux"], "-V"], env),
        "git": command([p["git"], "--version"], env),
        "git-lfs": command([p["git-lfs"], "version"], env),
        "python3": command([p["python3"], "--version"], env),
        "curl": command([p["curl"], "--version"], env).splitlines()[0],
        "tini": command([p["tini"], "--version"], env),
        "bash": command([p["bash"], "--version"], env).splitlines()[0],
    }
    require(observed["aq-worker"] == f"aq-worker {worker['version']}+{worker['source_revision']}",
            f"aq-worker reports {observed['aq-worker']!r}, not the pinned candidate")
    require(observed["aq-agent"].startswith("aq-agent "), "aq-agent does not identify itself")
    require(observed["aq-git"] == f"aq-git {identity['aq_git']['version']}", "aq-git version differs from pin")
    require(observed["tmux"] == "tmux 3.4", "tmux is not 3.4")
    require(observed["git"] == f"git version {identity['git']['version']}", "Git version differs from pin")
    require(observed["git-lfs"].split()[0] == f"git-lfs/{identity['git_lfs']['version']}",
            "Git LFS version differs from pin")
    match = re.fullmatch(r"Python 3\.(\d+)\.\d+", observed["python3"])
    require(match and int(match[1]) >= 11, "the fixture needs Python 3.11 or later")
    return observed


def elf_interpreter(path):
    with Path(path).open("rb") as stream:
        header = stream.read(64)
        if len(header) < 64 or header[:6] != b"\x7fELF\x02\x01":
            return False
        offset = struct.unpack_from("<Q", header, 32)[0]
        size, count = struct.unpack_from("<HH", header, 54)
        for index in range(min(count, 1024)):
            stream.seek(offset + index * size)
            entry = stream.read(size)
            if len(entry) == size and struct.unpack_from("<I", entry)[0] == 3:
                return True
    return False


def shared_libraries(layout, env):
    checked = []
    for name, path in layout.programs.items():
        real = str(Path(path).resolve())
        if elf_interpreter(real):
            output = command(["/usr/bin/ldd", real], env)
            require("not found" not in output, f"{name}: missing shared library")
            checked.append(name)
    return checked


def companions(layout, identity, env, home):
    """Native runner entry points, the session host loader, the result client and aq-git's contract."""
    p = layout.programs
    for subcommand in ("run-native", "check-native", "git-features"):
        command([p["aq-worker"], subcommand, "--help"], env, expect="--native-config")
    for subcommand in ("submit", "status"):
        command([p["aq-agent"], "result", subcommand, "--help"], env, expect=subcommand)
    # The session host has no version CLI: its loader must start and refuse missing arguments.
    command([p["aq-session-host"]], env, code=1, expect="helper needs mode and launch directory")
    contract = read_json(layout.metadata / "git-candidate.json", "aq-git candidate")["contract"]
    reply = json.loads(command([p["aq-git"], "--state-dir", str(Path(home) / "aq-git"), "--json",
                                "--git-executable", p["git"], "capabilities"], env))
    require(reply.get("ok") is True, "aq-git capabilities refused")
    capabilities = reply["result"]
    require(capabilities.get("version") == contract["version"]
            and capabilities.get("protocol_version") == contract["protocol_version"],
            "aq-git reports another contract version")
    missing = sorted(set(contract["operations"]) - set(capabilities.get("operations", [])))
    require(not missing, f"aq-git lacks pinned operations {missing}")
    lfs = command([p["git"], "lfs", "version"], env)
    require(lfs.split()[0] == f"git-lfs/{identity['git_lfs']['version']}", "git does not find the pinned Git LFS")
    return {"aq_git_operations": len(capabilities["operations"]), "git_lfs_via_git": lfs}


def tmux_vs16(layout, env, home):
    """The patched width model: U+26A0 U+FE0F takes two columns and X follows directly."""
    tmux, path = layout.programs["tmux"], str(Path(home) / "tmux.sock")
    try:
        command([tmux, "-u", "-S", path, "-f", "/dev/null", "new-session", "-d", "-s", "vs16", "-x", "20",
                 "-y", "2", "printf '\\342\\232\\240\\357\\270\\217X'; exec /bin/sleep 30"], env)
        cursor = "0"
        for _ in range(50):
            cursor = command([tmux, "-S", path, "display-message", "-p", "-t", "vs16", "#{cursor_x}"], env)
            if cursor != "0":
                break
            time.sleep(0.1)
        row = command([tmux, "-u", "-S", path, "capture-pane", "-p", "-t", "vs16"], env).split("\n")[0]
        require(cursor == "3" and row == VS16_ROW, f"tmux VS16 patch missing (cursor_x {cursor}, row {row!r})")
    finally:
        subprocess.run([tmux, "-S", path, "kill-server"], env=env, capture_output=True, timeout=10)
    return {"cursor_x": 3, "row": row}


class _Unix(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("sandbox", timeout=30)
        self.unix_path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(30)
        self.sock.connect(self.unix_path)


def sandbox_api(path, url):
    connection = _Unix(path)
    try:
        connection.request("GET", API + url)
        response = connection.getresponse()
        return response.status, response.read()
    except OSError as error:
        raise ProbeError(f"sandbox daemon unreachable at {path}: {error}") from None
    finally:
        connection.close()


def sandbox_prerequisites(socket_path, template=None, euid=None):
    """The docker-local backend's requirements for the dedicated daemon, and the template on it.

    `euid` defaults to this process's effective UID; tests substitute it.
    """
    euid = os.geteuid() if euid is None else euid
    path = Path(socket_path)
    require(str(path) not in MAIN_SOCKETS and os.path.realpath(path) not in MAIN_SOCKETS,
            f"refusing the main Docker socket {path}")
    try:
        info = path.lstat()
    except FileNotFoundError:
        raise ProbeError(f"missing sandbox socket: {path}") from None
    require(stat.S_ISSOCK(info.st_mode), f"sandbox socket is not a Unix socket: {path}")
    require(euid != 0, "the worker must not run as root")
    require(info.st_uid == euid, "sandbox socket is not owned by the worker UID")
    status, body = sandbox_api(str(path), "/info")
    require(status == 200, f"sandbox daemon /info returned {status}")
    daemon = json.loads(body)
    require("name=rootless" in daemon.get("SecurityOptions", []), "sandbox daemon is not rootless")
    require(daemon.get("CgroupDriver") == "systemd" and str(daemon.get("CgroupVersion")) == "2",
            "sandbox daemon lacks systemd cgroup v2 delegation")
    result = {"socket": str(path), "uid": info.st_uid, "server_version": daemon.get("ServerVersion"),
              "cgroup_driver": daemon["CgroupDriver"], "cgroup_version": str(daemon["CgroupVersion"])}
    if template is not None:
        require(re.fullmatch(r"sha256:[0-9a-f]{64}", template), "template must be an image ID sha256:<hex>")
        status, body = sandbox_api(str(path), f"/images/{template}/json")
        require(status == 200, f"template {template} is not on the sandbox daemon ({status})")
        found = json.loads(body).get("Id", "")
        require(found.removeprefix("sha256:") == template.removeprefix("sha256:"),
                "sandbox daemon returned another template image")
        result["template"] = template
    return result


def _run_tests(test_file, classes):
    """Subprocess entry: run named classes and print one JSON result line."""
    spec = importlib.util.spec_from_file_location("test_managed_checkpoints", test_file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    passed = []

    class Result(unittest.TextTestResult):
        def addSuccess(self, test):
            super().addSuccess(test)
            passed.append(test)

    suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(getattr(module, name))
                               for name in classes)
    result = unittest.TextTestRunner(stream=sys.stderr, verbosity=2, resultclass=Result).run(suite)

    def name(test):
        return f"{type(test).__name__}.{test._testMethodName}"
    print(json.dumps({"tests_run": result.testsRun, "passed": sorted(map(name, passed)),
                      "failures": sorted(name(t) for t, _ in result.failures),
                      "errors": sorted(name(t) for t, _ in result.errors),
                      "skipped": sorted(name(t) for t, _ in result.skipped)}))


def judge(result, expected):
    """Every expected test passed and nothing else ran, failed or was skipped."""
    expected = sorted(expected)
    require(not result["skipped"], f"required fixture tests were skipped: {result['skipped']}")
    require(not result["failures"] and not result["errors"],
            f"fixture tests failed: {result['failures'] + result['errors']}")
    require(result["passed"] == expected and result["tests_run"] == len(expected),
            f"fixture tests ran {result['tests_run']} and passed {result['passed']}, expected exactly {expected}")
    return {"tests_run": result["tests_run"], "passed": result["passed"], "skipped": [], "failed": []}


def fixture_tests(qualification, aq_git=None, require_central=False):
    """Run AgentAndPublication, and CentralBootstrap against `aq_git`, from a verified extraction."""
    qualification = Path(qualification)
    test_file = qualification / TEST_MODULE
    require(test_file.is_file(), f"missing artifact: fixture tests ({test_file})")
    env = {key: value for key, value in os.environ.items() if key != "AQ_CHECKPOINT_TEST_GIT"}
    classes, expected = ["AgentAndPublication"], list(AGENT_TESTS)
    if aq_git is not None:
        aq_git = Path(aq_git)
        require(aq_git.is_absolute() and aq_git.is_file() and os.access(aq_git, os.X_OK),
                f"missing artifact: aq-git for CentralBootstrap ({aq_git})")
        env["AQ_CHECKPOINT_TEST_GIT"] = str(aq_git)
        classes.append("CentralBootstrap")
        expected += CENTRAL_TESTS
    else:
        require(not require_central, "CentralBootstrap needs the pinned aq-git (AQ_CHECKPOINT_TEST_GIT)")
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="aq-checkpoint-tests-") as cwd:
        result = subprocess.run([sys.executable, "-I", "-B", str(Path(__file__).resolve()), "_run-tests",
                                 str(test_file), *classes], cwd=cwd, env=env, capture_output=True, text=True)
    lines = result.stdout.strip().splitlines()
    try:
        parsed = json.loads(lines[-1])
    except (IndexError, json.JSONDecodeError):
        raise ProbeError(f"fixture test runner produced no result (exit {result.returncode}): "
                         f"{result.stderr[-1500:]}") from None
    try:
        verdict = judge(parsed, expected)
    except ProbeError as error:
        raise ProbeError(f"{error}\n{result.stderr[-3000:]}") from None
    require(result.returncode == 0, f"fixture test runner exited {result.returncode}")
    verdict.update(classes=classes, aq_git=str(aq_git) if aq_git else None,
                   seconds=round(time.monotonic() - started, 1))
    return verdict


def record(layout):
    identity = identities(layout)
    with tempfile.TemporaryDirectory(prefix="aq-checkpoint-record-") as home:
        env = {"PATH": RUNTIME_PATH, "HOME": home, "LANG": "C.UTF-8"}
        identity["versions"] = versions(layout, identity, env)
    layout.identity.write_text(json.dumps(identity, indent=2, sort_keys=True) + "\n")
    return identity


def check(layout, socket_path, template):
    recorded = read_json(layout.identity, "recorded runtime identity")
    observed = identities(layout)
    require({k: v for k, v in recorded.items() if k != "versions"} == observed,
            "installed runtime differs from the identities recorded at build time")
    with tempfile.TemporaryDirectory(prefix="aq-checkpoint-check-") as home:
        env = {"PATH": RUNTIME_PATH, "HOME": home,
               "LANG": "C.UTF-8", "TERM": "xterm-256color"}
        observed_versions = versions(layout, observed, env)
        require(observed_versions == recorded.get("versions"), "program versions changed since build")
        evidence = {
            "schema_version": SCHEMA_VERSION, "kind": "aq.checkpoint-runtime.check",
            "identity": recorded,
            "shared_library_checks": shared_libraries(layout, env),
            "companions": companions(layout, observed, env, home),
            "tmux_vs16": tmux_vs16(layout, env, home),
            "sandbox": sandbox_prerequisites(socket_path, template),
        }
    evidence["fixture_tests"] = fixture_tests(layout.fixture, layout.programs["aq-git"], require_central=True)
    evidence["status"] = "passed"
    return evidence


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ["_run-tests"]:
        _run_tests(argv[1], argv[2:])
        return 0
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("record")
    checked = sub.add_parser("check")
    checked.add_argument("--sandbox-socket", required=True)
    checked.add_argument("--template", required=True)
    tests = sub.add_parser("fixture-tests")
    tests.add_argument("--qualification", type=Path, default=Layout().fixture)
    tests.add_argument("--aq-git", type=Path, default=os.environ.get("AQ_CHECKPOINT_TEST_GIT") or None)
    tests.add_argument("--require-central", action="store_true")
    args = parser.parse_args(argv)
    try:
        if args.command == "record":
            result = record(Layout())
        elif args.command == "check":
            result = check(Layout(), args.sandbox_socket, args.template)
        else:
            result = fixture_tests(args.qualification, args.aq_git, args.require_central)
    except ProbeError as error:
        print(json.dumps({"status": "failed", "error": str(error)}))
        print(f"checkpoint runtime probe failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
