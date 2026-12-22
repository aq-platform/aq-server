#!/usr/bin/env python3
"""Git workspaces X8: private GitHub and Docker Desktop qualification driver.

Runs five independent stages against one immutable candidate (the server
image digest of a packaged main build) and writes a machine-readable report
keyed by that digest (docs/operations/git-qualification.md):

  pinned_logo              read-only: a 131-byte LFS pointer at an exact
                           commit, hydrated through central Git LFS to the
                           150842-byte object it names; a local unrelated
                           edit keeps the pointer blob
  six_pins                 read-only: the parent's six gitlinks equal the
                           approved child commits, each child is fetched only
                           from its approved repository (never a declared
                           URL) and its listed files have the approved hashes
  private_publication      disposable private repository only: a code-only
                           commit, two asset versions, publication by node
                           Git, fresh downloads of both versions, cleanup
  submodule_checkpoint     the single-child checkpoint and cold resume
                           scenario (seam: AQ_QUAL_CHECKPOINT_SCENARIO); the
                           driver validates its evidence
  docker_desktop_copyback  archive copy-back, writable build output and mixed
                           child assets through `docker cp`; passes only on
                           Docker Desktop, plus the scenario's cold handoff
                           on Docker Desktop. Elsewhere the Linux result is
                           kept as linux_simulation evidence and the stage
                           stays pending.

A missing prerequisite leaves only its stage pending, names it, and schedules
a bounded revisit (`recheck`). Writes and cleanup are restricted to the
approved disposable repositories. Secrets come only from a private token
directory minted by `mint-tokens`; the report and evidence are scanned for
them before they are written.

  git-qualification.py preflight  --candidate D --commit C [--bindings F]
  git-qualification.py run        --candidate D --commit C --report-dir R [--stage S] [--force]
  git-qualification.py recheck    --report-dir R
  git-qualification.py mint-tokens --app-id N --key-file K --token-dir T --bindings F
  git-qualification.py fixture-run --report-dir R   (generated local fixtures; mode "fixture")
"""
import argparse
import base64
import contextlib
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import random
import re
import resource
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SCHEMA = "aq-git-qualification-1"
STAGES = ("pinned_logo", "six_pins", "private_publication", "submodule_checkpoint",
          "docker_desktop_copyback")
CONFIG = Path(__file__).with_name("git-qualification.json")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
SHA = re.compile(r"[0-9a-f]{40}")
SHA256 = re.compile(r"[0-9a-f]{64}")
POINTER = re.compile(rb"version https://git-lfs\.github\.com/spec/v1\noid sha256:([0-9a-f]{64})\nsize ([0-9]+)\n")
SCENARIO_PREREQ = "checkpoint_scenario (M10 child-first delivery, task 2730928f)"
SECRET_PATTERNS = [re.compile(p) for p in (
    r"gh[opsur]_[A-Za-z0-9]{16,}", r"github_pat_[A-Za-z0-9_]{16,}", r"(?i)authorization:\s*\S+\s+\S+",
    r"x-access-token:[^@\s]+", r"-----BEGIN [A-Z ]*PRIVATE KEY-----")]


class Outcome(Exception):
    def __init__(self, status, outcome, detail, prerequisite=None, evidence=None):
        super().__init__(detail)
        self.status, self.outcome, self.detail = status, outcome, detail
        self.prerequisite, self.evidence = prerequisite, evidence or {}


def pending(outcome, prerequisite, detail, evidence=None):
    return Outcome("pending", outcome, detail, prerequisite, evidence)


def failed(outcome, detail, evidence=None):
    return Outcome("fail", outcome, detail, None, evidence)


class Refused(Exception):
    """The run as a whole is refused (bad candidate, mismatched report, leaked secret)."""


def now_utc():
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0)


def iso(t):
    return t.isoformat().replace("+00:00", "Z")


def parse_iso(text):
    return dt.datetime.fromisoformat(text.replace("Z", "+00:00"))


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def disk_bytes(root):
    return sum(p.lstat().st_size for p in Path(root).rglob("*") if p.is_file() and not p.is_symlink())


def peak_rss_kib():
    return resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss


class Context:
    """Everything a stage may use: config, approved bindings, tokens, endpoints."""

    def __init__(self, candidate, commit, mode, config, bindings, token_dir, git_base, api_base,
                 central_lfs_url, scenario, work):
        if not DIGEST.fullmatch(candidate or ""):
            raise Refused(f"candidate must be an immutable sha256 digest, got {candidate!r}")
        if not SHA.fullmatch(commit or ""):
            raise Refused("commit must be a full lowercase SHA")
        self.candidate, self.commit, self.mode = candidate, commit, mode
        self.config, self.bindings = config, bindings
        self.token_dir = Path(token_dir) if token_dir else None
        self.git_base, self.api_base = git_base.rstrip("/"), api_base.rstrip("/")
        self.central_lfs_url, self.scenario, self.work = central_lfs_url, scenario, Path(work)
        self.secrets = set()
        self.results = {}

    # -- prerequisites ---------------------------------------------------
    def tool(self, name):
        if not shutil.which(name):
            raise pending("missing_tool", name, f"{name} is not installed on this runner")

    def binding(self, *keys):
        if self.bindings is None:
            raise pending("missing_bindings", "approved_bindings", "no approved bindings file was supplied")
        value = self.bindings
        for key in keys:
            if not isinstance(value, dict) or key not in value:
                raise pending("missing_bindings", "approved_bindings:" + ".".join(keys),
                              "the approved bindings do not declare " + ".".join(keys))
            value = value[key]
        return value

    def token(self, owner, access, repository=None):
        if self.token_dir is None:
            raise pending("missing_credentials", "github_app_token", "no GitHub App token directory was supplied")
        meta = self.token_dir.lstat() if self.token_dir.exists() else None
        if meta is None or not stat.S_ISDIR(meta.st_mode) or meta.st_mode & 0o077 or meta.st_uid != os.geteuid():
            raise pending("missing_credentials", "github_app_token",
                          "the token directory is missing or not private to this user")
        installations = json.loads(self._read_optional("installations.json") or "{}")
        if owner in installations.get("missing", []):
            raise pending("missing_installation", f"github_app_installation:{owner}",
                          f"the GitHub App is not installed for {owner}")
        path = self.token_dir / f"{owner}.{access}"
        if repository:
            if repository in installations.get("denied", {}).get(access, []):
                raise pending("missing_grant", f"grant:{repository}",
                              f"the GitHub App could not mint a {access} token for {repository}")
            scoped = self.token_dir / f"{owner}.{access}.{repository.rsplit('/', 1)[-1]}"
            if scoped.is_file():
                path = scoped
        if not path.is_file() or path.stat().st_mode & 0o077:
            raise pending("missing_credentials", f"github_app_token:{owner}.{access}",
                          f"no private {access} token for {owner}")
        token = path.read_text().strip()
        if not token:
            raise pending("missing_credentials", f"github_app_token:{owner}.{access}", "empty token file")
        self.secrets.add(token)
        return token

    def _read_optional(self, name):
        path = self.token_dir / name
        return path.read_text() if path.is_file() else None

    def scenario_cmd(self):
        if not self.scenario or not os.access(self.scenario, os.X_OK):
            raise pending("missing_scenario", SCENARIO_PREREQ,
                          "no executable checkpoint scenario is configured (AQ_QUAL_CHECKPOINT_SCENARIO)")
        return self.scenario

    def fingerprint(self):
        """What a recheck watches: a change makes pending stages eligible at once."""
        tokens = sorted(p.name for p in self.token_dir.iterdir()) if self.token_dir and self.token_dir.is_dir() else []
        docker = docker_os() if shutil.which("docker") else None
        state = {"bindings": sha256_bytes(json.dumps(self.bindings, sort_keys=True).encode()) if self.bindings else None,
                 "tokens": tokens, "central_lfs": sha256_bytes(self.central_lfs_url.encode()) if self.central_lfs_url else None,
                 "scenario": sha256_file(self.scenario) if self.scenario and Path(self.scenario).is_file() else None,
                 "docker": docker, "tools": [t for t in ("git", "git-lfs", "docker") if shutil.which(t)]}
        return "sha256:" + sha256_bytes(json.dumps(state, sort_keys=True).encode())

    # -- GitHub metadata -------------------------------------------------
    def repo_meta(self, full, access):
        """Check the repository's ID and visibility against the approved binding."""
        expected = self.binding("repositories", full)
        token = self.token(full.split("/")[0], access, full)
        request = urllib.request.Request(f"{self.api_base}/repos/{full}", headers={
            "Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"})
        try:
            with urllib.request.urlopen(request, timeout=20) as response:
                meta = json.load(response)
        except urllib.error.HTTPError as error:
            error.close()
            if error.code == 401:
                raise failed("credential_rejected", f"GitHub rejected the {access} token for {full.split('/')[0]}")
            if error.code in (403, 404):
                raise pending("missing_grant", f"grant:{full}",
                              f"the {access} token has no access to {full} (HTTP {error.code})")
            raise pending("github_unavailable", "github_api", f"GitHub API returned HTTP {error.code} for {full}")
        except (urllib.error.URLError, OSError) as error:
            raise pending("github_unavailable", "github_api", f"GitHub API unreachable: {error.__class__.__name__}")
        got = {"id": meta.get("id"), "private": meta.get("private"), "full_name": meta.get("full_name")}
        want = {"id": expected.get("id"), "private": expected.get("private"), "full_name": full}
        if got != want:
            changed = sorted(k for k in want if got[k] != want[k])
            raise failed("metadata_changed", f"{full}: {', '.join(changed)} differ from the approved binding")
        return token, meta["id"]

    def disposable(self, full):
        """Writes and cleanup only touch an approved, prefixed, private, non-read-only repository."""
        if (not disposable_name(self.config, self.bindings or {}, full)
                or not disposable_metadata(self.binding("repositories", full))):
            raise failed("fixture_not_disposable",
                         f"{full} is not an approved private disposable fixture; refusing to write")
        return full

    # -- Git -------------------------------------------------------------
    def url(self, full):
        return f"{self.git_base}/{full}.git"

    def git_env(self, token=None, lfs_url=None):
        home = self.work / "home"
        home.mkdir(parents=True, exist_ok=True)
        config = [("filter.lfs.clean", "git-lfs clean -- %f"), ("filter.lfs.smudge", "git-lfs smudge -- %f"),
                  ("filter.lfs.process", "git-lfs filter-process"), ("filter.lfs.required", "true"),
                  ("credential.helper", ""), ("user.name", "AQ qualification"),
                  ("user.email", "qualification@agent-q.invalid"), ("init.defaultBranch", "main"),
                  ("advice.detachedHead", "false")]
        if token and self.git_base.startswith("https://"):
            basic = base64.b64encode(f"x-access-token:{token}".encode()).decode()
            self.secrets.add(basic)
            config.append((f"http.{self.git_base}/.extraheader", f"AUTHORIZATION: basic {basic}"))
        if lfs_url:
            config.append(("lfs.url", lfs_url))
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home), "XDG_CONFIG_HOME": str(home),
               "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull, "GIT_TERMINAL_PROMPT": "0",
               "GIT_LFS_SKIP_SMUDGE": "1", "LANG": "C", "GIT_CONFIG_COUNT": str(len(config))}
        for i, (key, value) in enumerate(config):
            env[f"GIT_CONFIG_KEY_{i}"], env[f"GIT_CONFIG_VALUE_{i}"] = key, value
        return env

    def git(self, cwd, *args, env, data=None):
        result = subprocess.run(["git", "-C", str(cwd), *args], env=env, input=data,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if result.returncode:
            raise failed("git_error", f"git {args[0]} failed: {self.redact(result.stderr.decode(errors='replace'))[-400:]}")
        return result.stdout

    def fetch_exact(self, full, commit, dest, env, read_only=True):
        dest.mkdir(parents=True)
        self.git(dest, "init", "-q", env=env)
        self.git(dest, "remote", "add", "origin", self.url(full), env=env)
        if read_only:
            self.git(dest, "config", "remote.origin.pushurl", "read-only://refused", env=env)
        try:
            self.git(dest, "fetch", "-q", "--depth", "1", "origin", commit, env=env)
        except Outcome as error:
            if "not our ref" in error.detail:
                raise failed("commit_unavailable", f"{full} does not serve {commit[:12]}")
            raise
        self.git(dest, "checkout", "-q", "--detach", commit, env=env)
        counts = dict(line.split(": ") for line in self.git(dest, "count-objects", "-v", env=env).decode().splitlines())
        return {"objects": int(counts["count"]) + int(counts["in-pack"]),
                "object_kib": int(counts["size"]) + int(counts["size-pack"])}

    def lfs_pull(self, repo, path, env):
        try:
            self.git(repo, "lfs", "pull", "--include", path, env=env)
        except Outcome as error:
            if "invalid hash" in error.detail:
                raise failed("wrong_hash", f"the LFS object served for {path} does not match its pointer digest")
            raise

    def redact(self, text):
        for secret in sorted(self.secrets, key=len, reverse=True):
            text = text.replace(secret, "[redacted]")
        for pattern in SECRET_PATTERNS:
            text = pattern.sub("[redacted]", text)
        return text

    def leaks(self, data):
        return any(s and s in data for s in self.secrets) or any(p.search(data) for p in SECRET_PATTERNS)


def lfs_objects(repo):
    root = Path(repo) / ".git" / "lfs" / "objects"
    return sum(1 for p in root.rglob("*") if p.is_file()) if root.exists() else 0


# -- stages --------------------------------------------------------------

def stage_pinned_logo(ctx):
    cfg = ctx.config["read_only"]["logo"]
    ctx.tool("git")
    ctx.tool("git-lfs")
    token, repo_id = ctx.repo_meta(cfg["repository"], "read")
    if not ctx.central_lfs_url:
        raise pending("missing_runtime", "central_git_lfs",
                      "no packaged central Git LFS read probe endpoint (AQ_QUAL_CENTRAL_LFS_URL)")
    env = ctx.git_env(token, ctx.central_lfs_url)
    started = time.monotonic()
    repo = ctx.work / "logo"
    transfer = ctx.fetch_exact(cfg["repository"], cfg["commit"], repo, env)
    spec = f"{cfg['commit']}:{cfg['path']}"
    pointer = ctx.git(repo, "cat-file", "blob", spec, env=env)
    match = POINTER.fullmatch(pointer)
    if len(pointer) != cfg["pointer_size"] or not match or int(match[2]) != cfg["size"]:
        raise failed("pointer_changed", f"{cfg['path']} is not the {cfg['pointer_size']}-byte pointer "
                     f"to a {cfg['size']}-byte object (got {len(pointer)} bytes)")
    oid = match[1].decode()
    ctx.lfs_pull(repo, cfg["path"], env)
    hydrated = repo / cfg["path"]
    size = hydrated.stat().st_size if hydrated.exists() else 0
    if size != cfg["size"] or sha256_file(hydrated) != oid:
        raise failed("wrong_hash", f"the hydrated {cfg['path']} does not match its pointer digest")
    restore_secs = round(time.monotonic() - started, 3)
    blob = ctx.git(repo, "rev-parse", spec, env=env).decode().strip()
    (repo / "qualification-unrelated.txt").write_text(ctx.candidate + "\n")
    ctx.git(repo, "add", "qualification-unrelated.txt", env=env)
    ctx.git(repo, "commit", "-q", "-m", "Unrelated local edit (qualification)", env=env)
    after = ctx.git(repo, "rev-parse", f"HEAD:{cfg['path']}", env=env).decode().strip()
    dirty = ctx.git(repo, "status", "--porcelain", "--", cfg["path"], env=env).strip()
    if after != blob or dirty:
        raise failed("pointer_not_preserved", "an unrelated local edit changed the pointer blob")
    return {"repository": cfg["repository"], "repository_id": repo_id, "commit": cfg["commit"],
            "path": cfg["path"], "pointer_blob": blob, "pointer_size": len(pointer), "oid": "sha256:" + oid,
            "size": size, "lfs_source": "central_git_lfs",
            "measurements": {**transfer, "lfs_objects": lfs_objects(repo), "disk_bytes": disk_bytes(repo),
                             "restore_secs": restore_secs, "peak_rss_kib": peak_rss_kib()}}


def stage_six_pins(ctx):
    cfg = ctx.config["read_only"]["parent"]
    ctx.tool("git")
    pins = {path: ctx.binding("pins", path) for path in cfg["pins"]}
    token, parent_id = ctx.repo_meta(cfg["repository"], "read")
    env = ctx.git_env(token)
    started = time.monotonic()
    parent = ctx.work / "parent"
    transfer = ctx.fetch_exact(cfg["repository"], cfg["commit"], parent, env)
    tree = ctx.git(parent, "ls-tree", "-r", cfg["commit"], env=env).decode().splitlines()
    gitlinks = {line.split("\t", 1)[1]: line.split()[2] for line in tree if line.startswith("160000 ")}
    if sorted(gitlinks) != sorted(cfg["pins"]):
        raise failed("metadata_changed", f"the parent declares pins {sorted(gitlinks)}, expected {sorted(cfg['pins'])}")
    modules = ctx.git(parent, "config", "-f", ".gitmodules", "--get-regexp", r"^submodule\..*\.(path|url)$", env=env)
    declared, urls = {}, {}
    for line in modules.decode().splitlines():
        key, value = line.split(" ", 1)
        name, field = key[len("submodule."):].rsplit(".", 1)
        (declared if field == "path" else urls)[name] = value
    declared_url = {path: urls.get(name) for name, path in declared.items()}
    children = {}
    for path, pin in sorted(pins.items()):
        if gitlinks[path] != pin["commit"]:
            raise failed("stale_pin", f"{path} is pinned at {gitlinks[path][:12]}, approved {pin['commit'][:12]}")
        # The declared URL is only compared, never fetched.
        if declared_url.get(path) != f"https://github.com/{pin['repository']}.git":
            raise failed("metadata_changed", f"{path}: the declared URL is not the approved repository")
        child_token, child_id = ctx.repo_meta(pin["repository"], "read")
        child = ctx.work / "children" / path
        child_env = ctx.git_env(child_token)
        moved = ctx.fetch_exact(pin["repository"], pin["commit"], child, child_env)
        transfer = {k: transfer[k] + moved[k] for k in transfer}
        for name, want in sorted(pin["files"].items()):
            try:
                got = sha256_bytes(ctx.git(child, "cat-file", "blob", f"{pin['commit']}:{name}", env=child_env))
            except Outcome:
                got = None
            if got != want:
                raise failed("wrong_hash", f"{path}/{name} does not have the approved SHA-256")
        children[path] = {"repository": pin["repository"], "repository_id": child_id, "commit": pin["commit"],
                          "files": dict(sorted(pin["files"].items()))}
    return {"repository": cfg["repository"], "repository_id": parent_id, "commit": cfg["commit"], "pins": children,
            "measurements": {**transfer, "disk_bytes": disk_bytes(ctx.work / "parent") + disk_bytes(ctx.work / "children"),
                             "restore_secs": round(time.monotonic() - started, 3), "peak_rss_kib": peak_rss_kib()}}


def asset_bytes(candidate, version, size=65536):
    return random.Random(f"{candidate}/{version}").randbytes(size)


def stage_private_publication(ctx):
    ctx.tool("git")
    ctx.tool("git-lfs")
    full = ctx.disposable(ctx.binding("disposable", "publication"))
    token, repo_id = ctx.repo_meta(full, "write")
    env = ctx.git_env(token)
    branch = f"aq-qualification/{ctx.candidate[7:19]}"
    repo = ctx.work / "publication"
    repo.mkdir()
    ctx.git(repo, "init", "-q", env=env)
    ctx.git(repo, "remote", "add", "origin", ctx.url(full), env=env)
    ctx.git(repo, "fetch", "-q", "--depth", "1", "origin", "main", env=env)
    ctx.git(repo, "checkout", "-q", "-B", branch, "FETCH_HEAD", env=env)
    commits, pushed = {}, False
    try:
        (repo / ".gitattributes").write_text("qualification/*.bin filter=lfs diff=lfs merge=lfs -text\n")
        (repo / "qualification").mkdir(exist_ok=True)
        (repo / "qualification" / "code.txt").write_text(f"candidate {ctx.candidate}\n")
        ctx.git(repo, "add", ".gitattributes", "qualification/code.txt", env=env)
        ctx.git(repo, "commit", "-q", "-m", "Code-only change (qualification)", env=env)
        commits["code_only"] = ctx.git(repo, "rev-parse", "HEAD", env=env).decode().strip()
        expected = {}
        for version in ("asset_v1", "asset_v2"):
            data = asset_bytes(ctx.candidate, version)
            (repo / "qualification" / "asset.bin").write_bytes(data)
            ctx.git(repo, "add", "qualification/asset.bin", env=env)
            ctx.git(repo, "commit", "-q", "-m", f"Asset edit {version} (qualification)", env=env)
            commits[version] = ctx.git(repo, "rev-parse", "HEAD", env=env).decode().strip()
            expected[version] = sha256_bytes(data)
        started = time.monotonic()
        pushed = True
        ctx.git(repo, "push", "-q", "--force", "origin", f"HEAD:refs/heads/{branch}", env=env)
        publish_secs = round(time.monotonic() - started, 3)
        downloads = {}
        for version in ("asset_v1", "asset_v2"):
            fresh = ctx.work / f"fresh-{version}"
            started = time.monotonic()
            transfer = ctx.fetch_exact(full, commits[version], fresh, env)
            ctx.lfs_pull(fresh, "qualification/asset.bin", env)
            got = sha256_file(fresh / "qualification" / "asset.bin")
            if got != expected[version]:
                raise failed("wrong_hash", f"the fresh download of {version} does not match what was published")
            downloads[version] = {"commit": commits[version], "sha256": got, **transfer,
                                  "lfs_objects": lfs_objects(fresh), "disk_bytes": disk_bytes(fresh),
                                  "restore_secs": round(time.monotonic() - started, 3)}
        code_lfs = ctx.git(repo, "lfs", "ls-files", "--name-only", commits["code_only"], env=env).strip()
        if code_lfs:
            raise failed("metadata_changed", "the code-only commit unexpectedly carries LFS objects")
    finally:
        if pushed:
            # A failed push may have moved the ref before the response was lost.
            # Check the exact branch before deleting, and surface cleanup errors.
            ref = f"refs/heads/{branch}"
            if ctx.git(repo, "ls-remote", "--refs", "origin", ref, env=env):
                ctx.git(repo, "push", "-q", "origin", "--delete", branch, env=env)
    return {"repository": full, "repository_id": repo_id, "branch": branch, "commits": commits,
            "downloads": downloads, "cleanup": "run branch deleted",
            "measurements": {"publish_secs": publish_secs, "peak_rss_kib": peak_rss_kib()}}


SCENARIO_KEYS = {"build_node", "restore_node", "server_restarted", "child_commit", "child_main_after",
                 "restored_child_commit", "parent_commit", "restored_parent_commit", "files", "restored_files",
                 "child_squash", "parent_retry", "runtime", "measurements"}


def stage_submodule_checkpoint(ctx):
    cmd = ctx.scenario_cmd()
    parent = ctx.disposable(ctx.binding("disposable", "submodule_parent"))
    child = ctx.disposable(ctx.binding("disposable", "submodule_child"))
    _, parent_id = ctx.repo_meta(parent, "write")
    _, child_id = ctx.repo_meta(child, "write")
    out = ctx.work / "scenario.json"
    env = {k: v for k, v in os.environ.items() if not k.startswith("AQ_QUAL_")}
    if ctx.token_dir:
        env["AQ_QUAL_TOKEN_DIR"] = str(ctx.token_dir)
    result = subprocess.run([cmd, "--candidate", ctx.candidate, "--commit", ctx.commit, "--parent", parent,
                             "--child", child, "--evidence", str(out)], env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if result.returncode:
        raise failed("scenario_failed", "the checkpoint scenario exited "
                     f"{result.returncode}: {ctx.redact(result.stderr.decode(errors='replace'))[-400:]}")
    raw = out.read_text() if out.exists() else ""
    if ctx.leaks(raw):
        raise Refused("the checkpoint scenario's evidence contains a secret")
    try:
        ev = json.loads(raw)
    except ValueError:
        raise failed("invalid_evidence", "the checkpoint scenario wrote no JSON evidence")
    missing = SCENARIO_KEYS - set(ev) if isinstance(ev, dict) else SCENARIO_KEYS
    if missing:
        raise failed("invalid_evidence", f"the scenario evidence lacks {sorted(missing)}")
    if ev["build_node"] == ev["restore_node"] or ev["server_restarted"] is not True:
        raise failed("invalid_evidence", "the restore must follow a server restart on a second node")
    if ev["runtime"] not in ("docker_desktop", "linux_simulation"):
        raise failed("invalid_evidence", f"unknown runtime {ev['runtime']!r}")
    if not all(SHA.fullmatch(str(ev[k])) for k in ("child_commit", "child_main_after", "parent_commit")):
        raise failed("invalid_evidence", "commits must be full SHAs")
    if ev["child_main_after"] == ev["child_commit"]:
        raise failed("invalid_evidence", "child main did not advance before the restore")
    if ev["restored_child_commit"] != ev["child_commit"] or ev["restored_parent_commit"] != ev["parent_commit"]:
        raise failed("stale_pin", "the cold resume restored a different parent or child commit")
    if not ev["files"] or ev["files"] != ev["restored_files"]:
        raise failed("wrong_hash", "restored file hashes differ from the checkpoint's")
    if ev["parent_retry"] is not True or not ev["child_squash"]:
        raise failed("invalid_evidence", "child squash and parent retry were not exercised")
    if ev.get("candidate") != {"digest": ctx.candidate, "commit": ctx.commit}:
        raise failed("invalid_evidence", "the checkpoint scenario reported a different candidate")
    evidence = {**ev, "parent": parent, "parent_repository_id": parent_id, "child": child,
                "child_repository_id": child_id}
    if ev["runtime"] == "linux_simulation":
        raise pending("docker_desktop_absent", "docker_desktop", "the cold handoff ran as a Linux simulation",
                      {"linux_simulation": evidence})
    if not shutil.which("docker") or docker_os() != "Docker Desktop":
        raise pending("docker_desktop_absent", "docker_desktop", "the runner did not verify Docker Desktop")
    return evidence


def docker_os():
    result = subprocess.run(["docker", "info", "--format", "{{.OperatingSystem}}"],
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    return result.stdout.strip() if result.returncode == 0 else None


BUILD = ('cd "$AQ_WORK" && mkdir -p out && sha256sum parent.txt child/code.txt child/asset.bin > out/build.txt '
         '&& ./build.sh >> out/build.txt')


def copyback(ctx, image):
    """Archive copy-back through `docker cp`: bytes, modes, links and a writable output tree."""
    src = ctx.work / "copyback-src"
    (src / "child").mkdir(parents=True)
    (src / "parent.txt").write_text("parent\n")
    (src / "child" / "code.txt").write_text("child code\n")
    (src / "child" / "asset.bin").write_bytes(asset_bytes(ctx.candidate, "mixed_child_asset"))
    (src / "build.sh").write_text("#!/bin/sh\necho built\n")
    (src / "build.sh").chmod(0o755)
    (src / "asset-link").symlink_to("child/asset.bin")
    inputs = {p: sha256_file(src / p) for p in ("parent.txt", "child/code.txt", "child/asset.bin", "build.sh")}
    name = f"aq-qual-{ctx.candidate[7:19]}-{os.getpid()}"
    started = time.monotonic()

    def docker(*args):
        result = subprocess.run(["docker", *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if result.returncode:
            raise failed("copyback_mismatch", f"docker {args[0]} failed: {ctx.redact(result.stderr.decode(errors='replace'))[-300:]}")
        return result.stdout

    back = ctx.work / "copyback-back"
    try:
        docker("create", "--name", name, "--network", "none", "-e", "AQ_WORK=/work", image, "sh", "-ec", BUILD)
        docker("cp", str(src), f"{name}:/work")
        docker("start", "-a", name)
        docker("cp", f"{name}:/work", str(back))
    finally:
        subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    returned = {p: sha256_file(back / p) if (back / p).is_file() else None for p in inputs}
    build = (back / "out" / "build.txt").read_text() if (back / "out" / "build.txt").is_file() else ""
    inside = dict(reversed(line.split()) for line in build.splitlines() if len(line.split()) == 2)
    problems = [p for p in inputs if returned[p] != inputs[p]]
    problems += [p for p in ("parent.txt", "child/code.txt", "child/asset.bin") if inside.get(p) != inputs[p]]
    if not os.access(back / "build.sh", os.X_OK):
        problems.append("build.sh mode")
    if not (back / "asset-link").is_symlink() or os.readlink(back / "asset-link") != "child/asset.bin":
        problems.append("asset-link")
    if "built" not in build:
        problems.append("out/build.txt")
    if problems:
        raise failed("copyback_mismatch", f"archive copy-back changed {sorted(set(problems))}")
    return {"image": image, "files": inputs, "writable_output": "out/build.txt", "mixed_child_asset": "child/asset.bin",
            "measurements": {"copyback_secs": round(time.monotonic() - started, 3),
                             "disk_bytes": disk_bytes(back), "peak_rss_kib": peak_rss_kib()}}


def stage_docker_desktop_copyback(ctx):
    ctx.tool("docker")
    system = docker_os()
    if system is None:
        raise pending("missing_runtime", "docker_daemon", "the Docker daemon is not reachable")
    runtime = "docker_desktop" if system == "Docker Desktop" else "linux_simulation"
    evidence = {"runtime": runtime, "operating_system": system, "copyback": copyback(ctx, ctx.config["docker_image"])}
    if runtime != "docker_desktop":
        raise pending("docker_desktop_absent", "docker_desktop",
                      f"the daemon is {system!r}, not Docker Desktop; the copy-back ran as a Linux simulation",
                      {"linux_simulation": evidence})
    handoff = ctx.results.get("submodule_checkpoint", {})
    if handoff.get("status") != "pass" or handoff.get("evidence", {}).get("runtime") != "docker_desktop":
        raise pending("missing_scenario", SCENARIO_PREREQ + " on docker_desktop",
                      "copy-back passed on Docker Desktop; the cold handoff has no Docker Desktop evidence yet",
                      {"docker_desktop": evidence})
    return {**evidence, "cold_handoff": {k: handoff["evidence"][k] for k in ("build_node", "restore_node", "child_commit")}}


def copyback_needs_recheck(previous, checkpoint):
    if not previous:
        return False
    if previous["status"] != "pass":
        return previous["outcome"] == "missing_scenario" and checkpoint.get("status") == "pass"
    expected = previous["evidence"].get("cold_handoff", {})
    actual = checkpoint.get("evidence", {})
    return checkpoint.get("status") != "pass" or any(actual.get(key) != value for key, value in expected.items())


STAGE_FUNCS = {"pinned_logo": stage_pinned_logo, "six_pins": stage_six_pins,
               "private_publication": stage_private_publication,
               "submodule_checkpoint": stage_submodule_checkpoint,
               "docker_desktop_copyback": stage_docker_desktop_copyback}


# -- report --------------------------------------------------------------

def report_path(report_dir, candidate):
    return Path(report_dir) / f"{candidate.replace(':', '-')}.json"


def load_report(ctx, path):
    if not path.exists():
        return {"schema": SCHEMA, "candidate": {"digest": ctx.candidate, "commit": ctx.commit}, "mode": ctx.mode,
                "stages": {}}
    report = json.loads(path.read_text())
    if (report.get("schema"), report.get("candidate"), report.get("mode")) != (
            SCHEMA, {"digest": ctx.candidate, "commit": ctx.commit}, ctx.mode):
        raise Refused(f"{path.name} belongs to another candidate, commit, mode or schema; refusing to merge")
    return report


def revisit(ctx, previous, status, at):
    checks = (previous or {}).get("checks", 0) + 1
    limits = ctx.config["revisit"]
    if status == "pass" or checks >= limits["max_checks"]:
        return checks, None
    delay = min(limits["first_secs"] * 2 ** (checks - 1), limits["max_secs"])
    return checks, iso(at + dt.timedelta(seconds=delay))


def due(ctx, previous, fingerprint, at, force):
    if force or previous is None:
        return True
    if previous["status"] == "pass":
        return False
    if previous.get("fingerprint") != fingerprint:
        return True  # credentials, bindings or a runtime appeared or changed
    return previous.get("next_check_at") is not None and parse_iso(previous["next_check_at"]) <= at


def run_stages(ctx, report_dir, stages=STAGES, force=False, at=None):
    at = at or now_utc()
    path = report_path(report_dir, ctx.candidate)
    report = load_report(ctx, path)
    fingerprint = ctx.fingerprint()
    ctx.results = report["stages"]
    for name in STAGES:
        previous = report["stages"].get(name)
        subject = {"candidate": report["candidate"], "mode": ctx.mode, "stage": name}
        if previous and "subject" not in previous:
            # Re-observe old records before they can supply rollout evidence.
            previous = None
            del report["stages"][name]
        elif previous and previous["subject"] != subject:
            raise Refused("a stage belongs to another candidate, mode or stage")
        recheck = name == "docker_desktop_copyback" and copyback_needs_recheck(
            previous, report["stages"].get("submodule_checkpoint", {}))
        if name not in stages or not due(ctx, previous, fingerprint, at, force or recheck):
            continue
        stage_work = ctx.work / name
        shutil.rmtree(stage_work, ignore_errors=True)
        stage_work.mkdir(parents=True)
        base, ctx.work = ctx.work, stage_work
        try:
            outcome = Outcome("pass", "passed", "all checks passed", None, STAGE_FUNCS[name](ctx))
        except Outcome as result:
            outcome = result
        finally:
            ctx.work = base
            shutil.rmtree(stage_work, ignore_errors=True)
        checks, next_at = revisit(ctx, previous, outcome.status, at)
        report["stages"][name] = {
            "subject": subject,
            "status": outcome.status, "outcome": outcome.outcome, "prerequisite": outcome.prerequisite,
            "detail": ctx.redact(outcome.detail), "evidence": outcome.evidence,
            "checked_at": iso(at), "checks": checks, "next_check_at": next_at, "fingerprint": fingerprint}
    report["updated_at"] = iso(at)
    data = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if ctx.leaks(data):
        raise Refused("the report would contain a secret; nothing was written")
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(data)
    tmp.replace(path)
    return report


def summary(report):
    lines = [f"{report['candidate']['digest']} ({report['mode']})"]
    for name in STAGES:
        s = report["stages"].get(name)
        if s:
            need = f" [needs {s['prerequisite']}]" if s["prerequisite"] else ""
            lines.append(f"  {name}: {s['status']} {s['outcome']}{need} - {s['detail']}")
    return "\n".join(lines)


# -- GitHub App tokens -------------------------------------------------

def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def app_jwt(app_id, key_file):
    meta = os.stat(key_file)
    if meta.st_mode & 0o077 or meta.st_uid != os.geteuid():
        raise Refused("the GitHub App key file must be private to this user")
    issued = int(time.time()) - 60
    signing = b64url(b'{"alg":"RS256","typ":"JWT"}') + "." + b64url(
        json.dumps({"iat": issued, "exp": issued + 540, "iss": str(app_id)}).encode())
    signature = subprocess.run(["openssl", "dgst", "-sha256", "-sign", key_file], input=signing.encode(),
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True).stdout
    return signing + "." + b64url(signature)


def api_call(url, token, scheme="Bearer", body=None):
    request = urllib.request.Request(url, data=json.dumps(body).encode() if body is not None else None, headers={
        "Authorization": f"{scheme} {token}", "Accept": "application/vnd.github+json"},
        method="POST" if body is not None else "GET")
    with urllib.request.urlopen(request, timeout=20) as response:
        return json.load(response)


def disposable_name(config, bindings, full):
    read_only = {f["repository"] for f in config["read_only"].values()}
    read_only |= {p.get("repository") for p in bindings.get("pins", {}).values()}
    parts = full.split("/")
    return full not in read_only and len(parts) == 2 and parts[1].startswith(config["disposable_prefix"])


def disposable_metadata(repo):
    return repo.get("disposable") is True and repo.get("private") is True


def mint_tokens(app_id, key_file, token_dir, config, bindings, api_base):
    """Mint one read and one write installation token per owner, each scoped to its repositories."""
    jwt = app_jwt(app_id, key_file)
    read = {f["repository"] for f in config["read_only"].values()}
    read |= {p["repository"] for p in bindings.get("pins", {}).values()}
    write = {full for full in bindings.get("disposable", {}).values()
             if disposable_name(config, bindings, full)
             and disposable_metadata(bindings.get("repositories", {}).get(full, {}))}
    installations = {i["account"]["login"]: i["id"] for i in api_call(f"{api_base}/app/installations", jwt)}
    token_dir = Path(token_dir)
    token_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    token_dir.chmod(0o700)
    minted, missing = [], []
    denied = {"read": [], "write": []}

    def mint(owner, access, names, filename):
        try:
            token = api_call(f"{api_base}/app/installations/{installations[owner]}/access_tokens", jwt, body={
                "repositories": sorted(names), "permissions": {"contents": access, "metadata": "read"}})["token"]
        except urllib.error.HTTPError as error:
            if error.code not in (403, 404, 422):
                raise
            error.close()
            return False
        fd = os.open(token_dir / filename, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(token)
        minted.append(filename)
        return True
    for access, repos in (("read", read), ("write", write)):
        owners = {}
        for full in repos:
            owners.setdefault(full.split("/")[0], []).append(full.split("/")[1])
        for owner, names in sorted(owners.items()):
            if owner not in installations:
                missing.append(owner)
                continue
            scope = f"{owner}.{access}"
            if mint(owner, access, names, scope):
                continue
            # An incomplete installation can reject an entire scoped list.
            # Preserve access to the other fixtures and record exactly which
            # repositories could not get a grant.
            for name in sorted(names):
                if len(names) == 1 or not mint(owner, access, [name], f"{scope}.{name}"):
                    denied[access].append(f"{owner}/{name}")
    (token_dir / "installations.json").write_text(json.dumps({"missing": sorted(set(missing)), "denied": denied}))
    return minted, sorted(set(missing))


# -- generated fixtures (hermetic) ---------------------------------------

class FakeGitHub:
    """A local stand-in for the GitHub REST endpoints the driver reads."""

    def __init__(self):
        self.repos, self.tokens, self.calls = {}, set(), []
        self.denied_grants = set()
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def reply(self, code, body):
                data = json.dumps(body).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                fake.calls.append(("GET", self.path, self.headers.get("Authorization", "")))
                if self.path == "/app/installations":
                    return self.reply(200, [{"id": i, "account": {"login": o}} for o, i in fake.installations.items()])
                token = self.headers.get("Authorization", "").removeprefix("Bearer ")
                if token not in fake.tokens:
                    return self.reply(401, {"message": "Bad credentials"})
                full = self.path.removeprefix("/repos/")
                if full not in fake.repos:
                    return self.reply(404, {"message": "Not Found"})
                return self.reply(200, {"full_name": full, **fake.repos[full]})

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                fake.calls.append(("POST", self.path, body))
                if fake.denied_grants.intersection(body["repositories"]):
                    return self.reply(422, {"message": "Repository access denied"})
                token = f"ghs_fixture{len(fake.calls):04d}{random.getrandbits(64):016x}"
                fake.tokens.add(token)
                self.reply(201, {"token": token})

        self.installations = {}
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def _git(cwd, *args, env=None):
    return subprocess.run(["git", "-C", str(cwd), *args], check=True, env=env, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE).stdout.decode().strip()


def _fixture_env(root):
    home = Path(root) / "fixture-home"
    home.mkdir(parents=True, exist_ok=True)
    pairs = [("user.name", "fixture"), ("user.email", "fixture@agent-q.invalid"), ("init.defaultBranch", "main"),
             ("filter.lfs.clean", "git-lfs clean -- %f"), ("filter.lfs.smudge", "git-lfs smudge -- %f"),
             ("filter.lfs.process", "git-lfs filter-process"), ("filter.lfs.required", "true")]
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "GIT_CONFIG_NOSYSTEM": "1",
           "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_COUNT": str(len(pairs))}
    for i, (k, v) in enumerate(pairs):
        env[f"GIT_CONFIG_KEY_{i}"], env[f"GIT_CONFIG_VALUE_{i}"] = k, v
    return env


def _publish(remotes, full, files, env, lfs=None):
    """Create remotes/<full>.git with one commit on main holding `files`; return the commit."""
    bare = remotes / f"{full}.git"
    bare.parent.mkdir(parents=True, exist_ok=True)
    _git(remotes, "init", "-q", "--bare", str(bare), env=env)
    work = remotes.parent / "src" / full
    work.mkdir(parents=True)
    _git(work, "init", "-q", env=env)
    if lfs:
        (work / ".gitattributes").write_text(f"{lfs} filter=lfs diff=lfs merge=lfs -text\n")
    for name, data in files.items():
        (work / name).parent.mkdir(parents=True, exist_ok=True)
        (work / name).write_bytes(data)
    _git(work, "add", "-A", env=env)
    _git(work, "commit", "-q", "-m", "fixture", env=env)
    _git(work, "remote", "add", "origin", f"file://{bare}", env=env)
    _git(work, "push", "-q", "origin", "HEAD:refs/heads/main", env=env)
    return _git(work, "rev-parse", "HEAD", env=env), work


def build_fixtures(root, fake):
    """Generate every fixture locally. Returns (config, bindings, token_dir, git_base, central_lfs_url)."""
    root = Path(root)
    remotes = root / "remotes"
    env = _fixture_env(root)
    config = json.loads(CONFIG.read_text())
    logo_cfg = config["read_only"]["logo"]
    logo = random.Random("logo").randbytes(logo_cfg["size"])
    logo_commit, _ = _publish(remotes, logo_cfg["repository"], {logo_cfg["path"]: logo, "README.md": b"logo\n"},
                              env, lfs="*.png")
    logo_cfg["commit"] = logo_commit
    parent_cfg = config["read_only"]["parent"]
    pins, repos = {}, {}
    for i, path in enumerate(parent_cfg["pins"]):
        full = f"aq-platform/{path}"
        files = {"README.md": f"{path}\n".encode(), "src/lib.txt": f"{path} source {i}\n".encode()}
        commit, _ = _publish(remotes, full, files, env)
        pins[path] = {"repository": full, "commit": commit,
                      "files": {name: sha256_bytes(data) for name, data in files.items()}}
        repos[full] = {"id": 2000 + i, "private": False}
    modules = "".join(f'[submodule "{p}"]\n\tpath = {p}\n\turl = https://github.com/aq-platform/{p}.git\n'
                      for p in parent_cfg["pins"])
    parent_commit, work = _publish(remotes, parent_cfg["repository"], {".gitmodules": modules.encode()}, env)
    for path, pin in pins.items():
        _git(work, "update-index", "--add", "--cacheinfo", f"160000,{pin['commit']},{path}", env=env)
    _git(work, "commit", "-q", "-m", "pins", env=env)
    _git(work, "push", "-q", "origin", "HEAD:refs/heads/main", env=env)
    parent_cfg["commit"] = _git(work, "rev-parse", "HEAD", env=env)
    publication = "aq-platform/aq-qual-publication"
    _publish(remotes, publication, {"README.md": b"disposable\n"}, env)
    repos.update({logo_cfg["repository"]: {"id": 1001, "private": True},
                  parent_cfg["repository"]: {"id": 1002, "private": False},
                  publication: {"id": 3001, "private": True, "disposable": True},
                  "aq-platform/aq-qual-parent": {"id": 3002, "private": True, "disposable": True},
                  "aq-platform/aq-qual-child": {"id": 3003, "private": True, "disposable": True}})
    bindings = {"repositories": repos, "pins": pins,
                "disposable": {"publication": publication, "submodule_parent": "aq-platform/aq-qual-parent",
                               "submodule_child": "aq-platform/aq-qual-child"}}
    fake.repos.update({full: {"id": r["id"], "private": r["private"]} for full, r in repos.items()})
    fake.installations.update({"ElectricJack": 11, "aq-platform": 12})
    token_dir = root / "tokens"
    token_dir.mkdir(mode=0o700)
    for owner, access in (("ElectricJack", "read"), ("aq-platform", "read"), ("aq-platform", "write")):
        token = f"ghs_fixture{owner}{access}{random.getrandbits(64):016x}"
        fake.tokens.add(token)
        fd = os.open(token_dir / f"{owner}.{access}", os.O_WRONLY | os.O_CREAT, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(token)
    return config, bindings, token_dir, f"file://{remotes}", f"file://{remotes}/{logo_cfg['repository']}.git"


# -- CLI -----------------------------------------------------------------

def context_from_args(args, work):
    config = json.loads(Path(args.config).read_text())
    bindings = json.loads(Path(args.bindings).read_text()) if args.bindings else None
    return Context(args.candidate, args.commit, "trusted", config, bindings, args.token_dir or os.environ.get("AQ_QUAL_TOKEN_DIR"),
                   args.git_base, args.api_base, os.environ.get("AQ_QUAL_CENTRAL_LFS_URL"),
                   os.environ.get("AQ_QUAL_CHECKPOINT_SCENARIO"), work)


def require(condition, outcome, prerequisite, detail):
    if not condition:
        raise pending(outcome, prerequisite, detail)


def preflight(ctx):
    """Report, per stage, which prerequisites are missing, without any network call or write."""
    logo, parent = ctx.config["read_only"]["logo"]["repository"], ctx.config["read_only"]["parent"]["repository"]
    checks = {
        "pinned_logo": [lambda: ctx.tool("git"), lambda: ctx.tool("git-lfs"),
                        lambda: ctx.binding("repositories", logo), lambda: ctx.token(logo.split("/")[0], "read", logo),
                        lambda: require(ctx.central_lfs_url, "missing_runtime", "central_git_lfs",
                                        "no packaged central Git LFS read probe endpoint")],
        "six_pins": [lambda: ctx.tool("git"), lambda: ctx.token(parent.split("/")[0], "read", parent)] + [
            lambda p=p: ctx.binding("pins", p) for p in ctx.config["read_only"]["parent"]["pins"]],
        "private_publication": [lambda: ctx.tool("git-lfs"),
                                lambda: ctx.disposable(ctx.binding("disposable", "publication"))],
        "submodule_checkpoint": [ctx.scenario_cmd],
        "docker_desktop_copyback": [lambda: ctx.tool("docker"),
                                    lambda: require(docker_os() == "Docker Desktop", "docker_desktop_absent",
                                                    "docker_desktop", "the Docker daemon is not Docker Desktop"),
                                    ctx.scenario_cmd],
    }
    result = {}
    for stage, items in checks.items():
        missing = []
        for check in items:
            try:
                check()
            except Outcome as o:
                if all(m["prerequisite"] != o.prerequisite for m in missing):
                    missing.append({"outcome": o.outcome, "prerequisite": o.prerequisite, "detail": ctx.redact(o.detail)})
        result[stage] = {"ready": not missing, "missing": missing}
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--config", default=str(CONFIG))
    common.add_argument("--bindings", help="approved bindings JSON (repository IDs, six pins, disposable fixtures)")
    common.add_argument("--token-dir", help="private directory written by mint-tokens (or AQ_QUAL_TOKEN_DIR)")
    common.add_argument("--git-base", default="https://github.com")
    common.add_argument("--api-base", default="https://api.github.com")
    for name in ("preflight", "run"):
        p = sub.add_parser(name, parents=[common])
        p.add_argument("--candidate", required=True)
        p.add_argument("--commit", required=True)
        if name == "run":
            p.add_argument("--report-dir", required=True)
            p.add_argument("--stage", action="append", choices=STAGES)
            p.add_argument("--force", action="store_true", help="rerun stages that already passed")
    p = sub.add_parser("recheck", parents=[common])
    p.add_argument("--report-dir", required=True)
    p = sub.add_parser("mint-tokens", parents=[common])
    p.add_argument("--app-id", required=True, type=int)
    p.add_argument("--key-file", required=True)
    p = sub.add_parser("fixture-run")
    p.add_argument("--report-dir", required=True)
    args = parser.parse_args(argv)
    work = Path(tempfile.mkdtemp(prefix="aq-git-qualification-"))
    try:
        if args.command == "mint-tokens":
            if not args.token_dir or not args.bindings:
                raise Refused("mint-tokens needs --token-dir and --bindings")
            minted, missing = mint_tokens(args.app_id, args.key_file, args.token_dir, json.loads(Path(args.config).read_text()),
                                          json.loads(Path(args.bindings).read_text()), args.api_base.rstrip("/"))
            print(json.dumps({"minted": minted, "missing_installations": missing}))
            return 0
        if args.command == "fixture-run":
            fake = FakeGitHub()
            try:
                config, bindings, token_dir, git_base, lfs = build_fixtures(work / "fixtures", fake)
                ctx = Context("sha256:" + sha256_bytes(git_base.encode()), "0" * 40, "fixture", config, bindings,
                              token_dir, git_base, fake.url, lfs, os.environ.get("AQ_QUAL_CHECKPOINT_SCENARIO"), work / "run")
                report = run_stages(ctx, args.report_dir)
            finally:
                fake.close()
            print(summary(report))
            gits = [report["stages"][s]["status"] for s in ("pinned_logo", "six_pins", "private_publication")]
            return 0 if gits == ["pass"] * 3 and all(s["status"] != "fail" for s in report["stages"].values()) else 1
        if args.command == "recheck":
            status = 0
            for path in sorted(Path(args.report_dir).glob("sha256-*.json")):
                old = json.loads(path.read_text())
                if old.get("mode") != "trusted":
                    continue
                args.candidate, args.commit = old["candidate"]["digest"], old["candidate"]["commit"]
                report = run_stages(context_from_args(args, work / path.stem), args.report_dir)
                print(summary(report))
                status |= any(s["status"] == "fail" for s in report["stages"].values())
            return status
        ctx = context_from_args(args, work)
        if args.command == "preflight":
            print(json.dumps(preflight(ctx), indent=2))
            return 0
        report = run_stages(ctx, args.report_dir, tuple(args.stage or STAGES), args.force)
        print(summary(report))
        return 1 if any(s["status"] == "fail" for s in report["stages"].values()) else 0
    except Refused as error:
        print(f"git-qualification: refused: {error}", file=sys.stderr)
        return 2
    finally:
        with contextlib.suppress(OSError):
            shutil.rmtree(work)


if __name__ == "__main__":
    sys.exit(main())
