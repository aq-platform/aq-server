"""Image backend of the two-worker recovery test (Git workspaces X7).

Builds the X7a native runtime (`checkpoint-runtime`) and the successor-aware
`handoff-template` from Dockerfile.worker, loads the template on the dedicated
rootless sandbox daemon, and starts a disposable development stack
(PostgreSQL, Graph, central aq-git and the server, compose.yaml plus
compose.dev.yaml) seeded with a local upstream remote. The two workers are
`aq-worker run --service-config` processes on the runner, each with its own
enrolled service profile, configuration, state and runtime roots. They run on
the runner rather than in containers because the docker-local backend bind
mounts worker-side paths (the agent channel, the transcript and the worker
binary itself) that the sandbox daemon resolves on its own filesystem. Their
programs are copied out of the runtime image and must match the identities
that image recorded at build time.

Everything goes through supported interfaces: Compose, the admin and worker
HTTP APIs, Graph mutations, central aq-git requests, SIGTERM to a node
service, and read-only SQL for evidence. Nothing here adds or uses a server
fault hook, and no credential leaves the disposable stack: the Claude-shaped
fixture ignores the disposable login material the server leases.
"""
from contextlib import contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid

import handoff_scenarios as hs
import handoff_publication as hp

ROOT = hs.ROOT
TEMPLATE_TARGET = "handoff-template"
RUNTIME_TARGET = "checkpoint-runtime"
TEMPLATE_VERSION = "2.1.357 (deterministic AQ handoff fixture)"
# Programs the nodes run, as the runtime image installs them.
PROGRAMS = {"aq-worker": "/usr/local/bin/aq-worker", "aq-session-host": "/usr/local/bin/aq-session-host",
            "aq-agent": "/usr/local/bin/aq-agent", "tmux": "/usr/local/bin/tmux", "aq-git": "/usr/local/bin/aq-git"}
GIT_RUNTIME = "/opt/aq-git-runtime"
COPIED_PROGRAMS = {**{name: name for name in PROGRAMS},
                   "git": "git-runtime/bin/git", "git-lfs": "git-runtime/bin/git-lfs"}
OBSERVATION = "/tmp/aq-handoff-fixture.json"
# The disposable upstream lives in central aq-git's writable volume.
UPSTREAM = "/var/lib/aq/remotes/handoff.git"
# Run in aq-git with $1 the ancestor and $2 the commit: "yes" once a repository has both, related.
DESCENDS = """for objects in $(find /var/lib/aq -type d -name objects -prune); do
  dir=${objects%/objects}
  git --git-dir "$dir" cat-file -e "$2^{commit}" 2>/dev/null || continue
  git --git-dir "$dir" merge-base --is-ancestor "$1" "$2" && echo yes && exit 0
done
echo no"""
GIT_IDENTITY = ("-c user.name='AQ Recovery Fixture' -c user.email=fixture@invalid -c core.hooksPath=/dev/null")
# Bounds for one CI run; each wait records its duration in the case evidence.
RUNNING_S = 600
HANDOFF_S = 240
SETTLE_S = 600
# What `aq-worker service enroll` writes (aq-node-service ServiceConfig): the stop grace, after
# which the service forces its slots, and the margin its unit allows beyond it (STOP_MARGIN).
DEFAULT_GRACE_MS = 120000
STOP_MARGIN_S = 30
# A Unix socket path holds at most 103 bytes (sun_path less its NUL); aq-worker refuses longer
# ones ("socket path ... exceeds 103 bytes; shorten runtime_root"). Its deepest socket under the
# runtime root, with the widest slot directory and a session UUID:
SOCKET_PATH_MAX = 103
DEEPEST_SOCKET = "/aq/{profile}/99-99/host/00000000-0000-0000-0000-000000000000/terminal-reader.sock"


def check_socket_paths(runtime_root, profile):
    """Fail before enrollment when the node's deepest socket path cannot fit."""
    path = str(runtime_root) + DEEPEST_SOCKET.format(profile=profile)
    if len(path.encode()) > SOCKET_PATH_MAX:
        raise hs.ScenarioError(f"socket path {path} is {len(path.encode())} bytes, over the "
                               f"{SOCKET_PATH_MAX}-byte limit: shorten the runtime root or the profile name")
POLL_S = 3
# aq_admission::scoped_presence QUALIFICATION_PREFIX and MAX_TTL_MS.
PRESENCE_PREFIX = "aq.scoped-material-presence-qualification/"
PRESENCE_MAX_TTL_MS = 30000
SYNC_EVERY_S = 15
SERVER_LOG = "info,aq_refusal=debug,aq_delivery_dispatch=debug,aq_server::profiled_execution=debug"
# The harness every task runs on (aq-worker FIXTURE_HARNESS): Claude's docker-local recipe with
# the template's scripted agent as its CLI. It has no catalog entry, so no bundle and no provider
# login, and only these nodes declare it (scripts/profiled.py AQ_STACK_HARNESS).
FIXTURE = "fixture"
FIXTURE_ENVIRONMENT = {"AQ_STACK_HARNESS": FIXTURE, "AQ_STACK_DEFAULT_ROLE": "fixture-developer",
                       "AQ_STACK_DEFAULT_INTELLIGENCE": FIXTURE}
FIXTURE_DOCUMENTS = (
    ("execution-profiles", "sandbox", ("fixture-sandbox", (
        ("id: sandbox\n", "id: fixture-sandbox\n"), ("harnesses: [claude]", f"harnesses: [{FIXTURE}]"),
        ("- claude: owner-claude-subscription", f"- {FIXTURE}: owner-claude-subscription")))),
    ("roles", "developer", ("fixture-developer", (
        ("id: developer\n", "id: fixture-developer\n"), ("execution: sandbox\n", "execution: fixture-sandbox\n")))),
    ("intelligence-profiles", "standard-high", (FIXTURE, (
        ("id: standard-high\n", f"id: {FIXTURE}\n"),
        ("| anthropic | claude-sonnet-5-5 | high | claude |", f"| anthropic | claude-sonnet-5-5 | default | {FIXTURE} |")))),
)

# X7d: the fake forge's repository of the project registered through the dashboard route.
PUBLISHED = "handoff-published"
# The production publication path runs the delivery playbook and its project Settings
# (required_checks), which only a server built with the release features has
# (scripts/release-pair.py PRODUCTION_FEATURES; the test keeps the two equal).
PRODUCTION_FEATURES = "project_environments,supervisor_full_access,provider_records,scoped_playbooks"
# How long a push that never landed may wait for the host's automatic re-send before the case uses
# the owner's result.publication.redispatch: the host announces an undecided result again after
# delivery-limits.decision_repeat_ms (120 s by default), so this covers one repeat with slack.
AUTOMATIC_RESEND_S = 300


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def sha_file(path):
    with Path(path).open("rb") as stream:
        import hashlib
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify_programs(identity, directory):
    """The copied programs are byte for byte the ones the runtime image recorded."""
    rows = {row["name"]: row for row in identity.get("programs", [])}
    verified = {}
    for name, relative_path in COPIED_PROGRAMS.items():
        row = rows.get(name)
        if row is None:
            raise hs.ScenarioError(f"the runtime identity records no {name}")
        found = sha_file(Path(directory) / relative_path)
        if found != row["sha256"]:
            raise hs.ScenarioError(f"{name} copied from the runtime differs from its recorded identity")
        verified[name] = found
    return verified


def node_document(socket, image, digest):
    """What scripts/profiled.py reads as the node's docker-local settings (BASE/worker/node.json)."""
    return {"docker_local": {"socket": socket, "shared_root_fs": True,
                             "templates": [{"image": image, "digest": digest}]}}


PINNED = re.compile(r"[a-z0-9][a-z0-9./:_-]*@(sha256:[0-9a-f]{64})")


def pinned_template(repo_digests):
    """The template's launch reference as the sandbox daemon holds it. aq-worker's docker-local
    backend accepts only `name@sha256:<digest>` and resolves it through the image's RepoDigests
    (DockerLocalConfig check_templates, holds_image); with a bare tag every slot reported no
    launch template and every poll was refused (CI run 50830312841)."""
    for reference in repo_digests or []:
        found = PINNED.fullmatch(str(reference))
        if found:
            return reference, found[1]
    raise hs.ScenarioError(f"the sandbox daemon reports no digest-pinned reference for the template: {repo_digests!r}")


def shell_quote(text):
    return "'" + text.replace("'", "'\\''") + "'"


def base_script(files, message, *, create=False):
    """Shell run in the aq-git container: replace the upstream main's tree with `files`."""
    lines = ["set -eu", f"R={UPSTREAM}", 'W="$R.work"', 'rm -rf "$W"']
    if create:
        lines += ['mkdir -p "${R%/*}"', 'test -d "$R" || git init -q --bare --initial-branch=main "$R"']
    lines += ['git clone -q "$R" "$W" 2>/dev/null', 'cd "$W"', "git rm -q -r --ignore-unmatch -- . >/dev/null"]
    for name, text in sorted(files.items()):
        lines += [f"mkdir -p \"$(dirname {shell_quote(name)})\"", f"printf '%s' {shell_quote(text)} > {shell_quote(name)}"]
    lines += ["git add -A", f"git {GIT_IDENTITY} commit -q --allow-empty -m {shell_quote(message)}",
              "git push -q origin HEAD:refs/heads/main", "git rev-parse HEAD", 'cd /', 'rm -rf "$W"']
    return "\n".join(lines) + "\n"


GRAPH_MANIFEST = "protocol/agent-access/v1/upstream/manifest.json"
GRAPH_CONTEXT = re.compile(r"(?m)^\s+context: (https://github\.com/[A-Za-z0-9_.-]+/aq-graph\.git)#[0-9a-f]{40}\s*$")


def graph_source(dev_compose, manifest):
    """The aq-graph repository compose.dev.yaml builds from, at the revision the server's retained
    upstream contract names. compose.dev.yaml's default (the manifest's older fixture revision) and
    the released image compose.yaml pins both answer Context without `omitted_relationships`, which
    that contract requires, so every offer was refused at "Graph task context read" (CI runs
    50830312841, 50836506442 and 50842280645)."""
    found = GRAPH_CONTEXT.findall(dev_compose)
    revision = str(manifest.get("source_revision", ""))
    if len(found) != 1 or manifest.get("repository") != "aq-graph" or not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise hs.ScenarioError("no single aq-graph source and retained contract revision to build the Graph from")
    return found[0], revision


def media_root(intelligence):
    """The private result-media root the generated [result_media] section names (scripts/profiled.py)."""
    import tomllib
    root = tomllib.loads(Path(intelligence).read_text()).get("result_media", {}).get("root", "")
    if not root.startswith("/var/lib/aq/") or ".." in root.split("/"):
        raise hs.ScenarioError(f"the generated [result_media] root {root!r} is not on the server's /var/lib/aq volume")
    return root


def media_root_script(root):
    """Shell run as the server user: the root the server opens at startup but never creates (demo.sh media)."""
    quoted = shell_quote(root)
    return f"mkdir -p {quoted}\nchmod 0700 {quoted}\ntest -O {quoted}\n"


def service_grace_ms(text):
    """The stop grace an enrolled node's service.toml sets (the service's default when absent)."""
    import tomllib
    grace = tomllib.loads(text).get("shutdown_grace_ms", DEFAULT_GRACE_MS)
    if not isinstance(grace, int) or grace <= 0:
        raise hs.ScenarioError(f"service.toml sets no usable shutdown_grace_ms ({grace!r})")
    return grace


def stop_wait_s(grace_ms):
    """How long a SIGTERM'd node may take: its grace, then its forced stop inside the stop margin."""
    return grace_ms / 1000 + STOP_MARGIN_S + 30


def template_state_dir(native, base):
    """Create the state directory the generated native template names (scripts/profiled.py:
    $AQ_STACK_HOME/node/state). Each node registration loads the enrolled template and validates
    it first (aq-worker NativeConfig::validate_storage). The directory must exist, have a canonical
    path, belong to the worker's user and have mode 0700. Only then does the service point each
    slot at its own state. scripts/node-run.py creates it for a run-native node. A service node
    never creates it, and without it no node registered or polled (CI runs 50662773108 and
    50672101443)."""
    state = Path(json.loads(Path(native).read_text())["state_dir"])
    base = Path(base)
    if not state.is_absolute() or base not in state.parents or ".." in state.parts:
        raise hs.ScenarioError(f"the native template's state directory {state} is not inside the stack {base}")
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(state, 0o700)
    if state.resolve() != state:
        raise hs.ScenarioError(f"the native template's state directory {state} is not a canonical path")
    return state


def presence_qualification(native):
    """Check the scoped-presence qualification the generated native template names, as the pinned
    aq-worker does before each slot registers (NativeConfig::presence_profile and
    QualifiedPresenceProfile::from_definition) and aq-server does for each inventory (presence
    Loaded::load). A slot that fails it never registers, so the server refuses its transport
    observations (403, identity=claimed) and the task is never offered. CI run 50694307060 failed
    this way: profiled.py named the qualification without the namespace suffix."""
    native = json.loads(Path(native).read_text())
    reference = native.get("inventory_reference") or {}
    raw = Path(native["inventory_definition"]).read_bytes()
    if len(raw) > 8192 or hashlib.sha256(raw).hexdigest() != reference.get("digest"):
        raise hs.ScenarioError("the native template's presence qualification definition differs from its pin")
    body = json.loads(raw)
    identifier = str(reference.get("id", ""))
    if not identifier.startswith(PRESENCE_PREFIX) or identifier == PRESENCE_PREFIX:
        raise hs.ScenarioError(f"the native template's presence qualification {identifier!r} is not in the "
                               f"{PRESENCE_PREFIX}<name> namespace the worker and server require")
    if (body.get("adapter"), body.get("adapter_qualification")) != (native.get("inventory_adapter"),
                                                                    native.get("inventory_evidence")):
        raise hs.ScenarioError("the presence qualification names another adapter or evidence than the native template")
    runtime = native.get("runtime") or {}
    if (body.get("runtime"), body.get("runtime_qualification")) != (runtime.get("runtime"), runtime.get("qualification")):
        raise hs.ScenarioError("the presence qualification names another runtime than the native template")
    age, ttl, inventory_ttl = body.get("maximum_age_ms"), body.get("maximum_ttl_ms"), native.get("inventory_ttl_ms")
    if not (body.get("schema_version") == 1 and all(isinstance(v, int) for v in (age, ttl, inventory_ttl))
            and 1000 <= ttl <= age <= PRESENCE_MAX_TTL_MS and 1000 <= inventory_ttl <= ttl):
        raise hs.ScenarioError("the presence qualification's version, age or TTL bounds are invalid")
    return identifier


def export_base(request_bytes):
    """The base commit of a launch source export request (profiled_source_exports.request_bytes)."""
    request = json.loads(request_bytes)
    base = request.get("base") or {}
    return base.get("hex")


class Node:
    """One enrolled service machine: its profile, directories, process and identity."""

    def __init__(self, name, home, runtime_root):
        self.name = name
        self.home = Path(home)
        self.runtime_root = Path(runtime_root)
        # Short: the profile names a directory on every socket path (worker-revoked overflowed).
        self.profile = "aq-" + name.removeprefix("worker-")
        self.process = None
        self.log = None
        self.peak_rss = 0
        self.grace_ms = DEFAULT_GRACE_MS

    @property
    def env(self):
        return {"HOME": str(self.home), "XDG_CONFIG_HOME": str(self.home / "config"),
                "XDG_STATE_HOME": str(self.home / "state"), "XDG_RUNTIME_DIR": str(self.runtime_root)}

    @property
    def config_dir(self):
        return self.home / "config/agent-q/service" / self.profile

    @property
    def state_root(self):
        return self.home / "state/agent-q/service" / self.profile

    def slot_worker(self):
        text = (self.config_dir / "slots/1/worker.toml").read_text()
        import tomllib
        return tomllib.loads(text)

    def sample(self):
        if self.process and self.process.poll() is None:
            try:
                for line in Path(f"/proc/{self.process.pid}/status").read_text().splitlines():
                    if line.startswith("VmHWM:"):
                        self.peak_rss = max(self.peak_rss, int(line.split()[1]) * 1024)
            except OSError:
                pass


class ImageBackend:
    """Disposable stack plus two node services; see the module docstring."""
    kind = "images"
    slots = 1

    def __init__(self, env=None, evidence_dir=None, publication=False):
        self.env = dict(os.environ if env is None else env)
        self.runtime = load("checkpoint_runtime", "checkpoint-runtime.py")
        self.dev = load("dev_stack", "dev-stack.py")
        # Created in setup, which runs only after preflight found every fixture.
        self.work = self.base = None
        self.evidence = Path(evidence_dir) if evidence_dir else None
        self.logs = None
        self.session = None
        self.project = "aq-handoff-" + uuid.uuid4().hex[:10]
        self.nodes = {}
        self.runtime_roots = []
        self.seen = {}
        self.generations = {}
        self.ids = {}
        self.last_sync = 0.0
        self.commands = []
        self.configured = False
        self.prepared = {}
        self.compose_overrides = []
        self.ports = {"AQ_DEV_ADMIN_PORT": "0", "AQ_DEV_WORKER_PORT": "0", "AQ_DEV_GRAPH_PORT": "0"}
        self.task_workspaces = {}
        self.task_projects = {}
        # X7d: the fake forge and the projects registered against it, only when a selected case
        # needs them; the X7 cases and the LFS custody sibling keep their stack unchanged.
        self.publication = hp.Publication(self) if publication else None
        # The server image: release features with the forge, the plain CI build otherwise.
        self.server_name = "server-production" if publication else "server"
        if self.publication:
            prepare = self.dev.prepare

            def with_forge():
                # As the LFS custody driver does: the settlement copy is config.toml plus [playbooks],
                # so the forge's tables go right after the generated vault in both.
                value = prepare()
                vault = Path(value["AQ_VAULT_DIR"])
                config = vault / "config.toml"
                previous = config.read_text()
                updated = self.publication.vault(previous)
                playbooks = vault / "playbooks.toml"
                if playbooks.exists() and updated != previous:
                    retained = playbooks.read_text()
                    if not retained.startswith(previous):
                        raise hs.ScenarioError("settlement configuration lost its generated prefix")
                    playbooks.write_text(updated + retained[len(previous):])
                config.write_text(updated)
                return value
            self.dev.prepare = with_forge

    @contextmanager
    def timed(self, phase):
        """Keep phase and wait durations, including failures, in the retained evidence."""
        entry = {"phase": phase, "started_at": hs.utc(), "outcome": "failed"}
        started = time.monotonic()
        self.ids.setdefault("timings", []).append(entry)
        try:
            yield
            entry["outcome"] = "passed"
        finally:
            entry.update(duration_ms=int((time.monotonic() - started) * 1000), finished_at=hs.utc())

    # Commands ---------------------------------------------------------

    def run(self, argv, *, label, input=None, check=True, timeout=600, env=None, secret=False, quiet=False):
        """Run one command; its output goes to logs/<label>.log. A quiet (polling) command is
        listed in the evidence only when it fails."""
        started = hs.utc()
        result = subprocess.run(argv, cwd=ROOT, input=input, capture_output=True, text=True, timeout=timeout,
                                env={**os.environ, **self.prepared, **(env or {})})
        if not secret:
            (self.logs / f"{label}.log").write_text(hs.sanitize(result.stdout + result.stderr))
        if not quiet or result.returncode:
            self.commands.append({"label": label, "command": hs.sanitize([str(a) for a in argv]),
                                  "exit_code": result.returncode, "started_at": started, "finished_at": hs.utc()})
        if check and result.returncode:
            raise hs.ScenarioError(f"{label} exited {result.returncode} (log logs/{label}.log)")
        return result.stdout

    def stack_env(self):
        """The disposable stack's environment: dev-stack.py, profiled.py and Compose read it."""
        return {"COMPOSE_PROJECT_NAME": self.project, "AQ_STACK_HOME": str(self.base),
                "AQ_DEV_STATE_DIR": str(self.base / "state"), "AQ_SECRETS_DIR": str(self.base / "secrets"),
                "AQ_STACK_D1": "1", "AQ_STACK_WORKER_SRC": str(self.work / "worker-source"),
                "AQ_STACK_TMUX": str(self.base / "runtime/tmux"),
                "AQ_SERVER_IMAGE": self.project + "-server:candidate",
                # X7d: central aq-git serves git smart HTTP for the delivery-enrolled project's grants.
                # Each prepare() regenerates the vault without the forge's tables, then appends them: only
                # an explicit replacement of the operator section accepts that (dev_vault.write_vault).
                **({"AQ_GIT_HTTP_SOCKET": "/run/aq-git/git-http.sock", "AQ_DEV_REPLACE_OPERATOR_SECTION": "1"}
                   if self.publication else {}),
                **self.ports}

    def compose(self, *args, label, **kwargs):
        files = [ROOT / "compose.yaml", ROOT / "compose.dev.yaml", *self.compose_overrides]
        return self.run(["docker", "compose", *[arg for f in files for arg in ("-f", str(f))], *args],
                        label=label, **kwargs)

    def query(self, query, *params, label="sql"):
        """`query` with :'p0'-style parameters, read through psql on stdin."""
        args = []
        for index, value in enumerate(params):
            args += ["-v", f"p{index}={value}"]
        out = self.compose("exec", "-T", "postgres", "sh", "-ec",
                           'export PGPASSWORD="$(cat /run/secrets/postgres_password)"; exec psql -X -q -h 127.0.0.1 -U agent_q '
                           '-d agent_q -v ON_ERROR_STOP=1 -tA "$@"', "sh", *args, label=label, input=query + "\n",
                           quiet=True)
        return out.strip()

    def rows(self, query, *params, label="sql"):
        """JSON rows: `query` must select one json value per row."""
        return [json.loads(line) for line in self.query(query, *params, label=label).splitlines() if line.strip()]

    def http(self, url, body=None, *, token=None, expected=(200, 201), method=None):
        headers = {"X-AQ-Request": "1"}
        if token:
            headers["Authorization"] = "Bearer " + token
        data = None if body is None else json.dumps(body).encode()
        if data is not None:
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(url, data, headers, method=method or ("POST" if data is not None else "GET"))
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                status, raw = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, raw = error.code, error.read()
        try:
            value = json.loads(raw) if raw else None
        except ValueError:
            value = {"body": raw[:400].decode(errors="replace")}
        if expected is not None and status not in expected:
            raise hs.ScenarioError(f"HTTP {url.split('/', 3)[-1]}: {status} {hs.sanitize(str(value))[:300]}")
        return status, value

    def wait(self, description, check, seconds):
        with self.timed("wait: " + description):
            deadline = time.monotonic() + seconds
            last = None
            while time.monotonic() < deadline:
                for node in self.nodes.values():
                    node.sample()
                self.refresh_sources()
                try:
                    value = check()
                    if value:
                        return value
                except hs.ScenarioError as error:
                    last = error
                time.sleep(POLL_S)
            raise hs.ScenarioError(f"timed out after {seconds}s waiting for {description}"
                                   + (f" (last error: {last})" if last else ""))

    # Setup -------------------------------------------------------------

    def image(self, name, tag, build):
        """Host image `tag`: built here, or loaded from what an earlier job of the same CI run
        built with this code (AQ_HANDOFF_IMAGES_DIR) and then checked to be that very image."""
        self.session.host_images.append(tag)
        directory = self.env.get("AQ_HANDOFF_IMAGES_DIR")
        if directory:
            saved = json.loads((Path(directory) / f"{name}.json").read_text())
            if saved["inputs"] != self.image_inputs(name):
                raise hs.ScenarioError(f"the saved {name} image was built from other inputs: {saved['inputs']}")
            self.session.host_images.append(saved["tag"])
            self.run(["docker", "load", "-i", str(Path(directory) / f"{name}.tar")], label="load-" + name)
            self.run(["docker", "tag", saved["tag"], tag], label="tag-" + name)
        else:
            build()
        found = self.run(["docker", "image", "inspect", "--format", "{{.Id}}", tag], label="inspect-" + name).strip()
        if directory and found != saved["image_id"]:
            raise hs.ScenarioError(f"the loaded {name} image is {found}, not the built {saved['image_id']}")
        return found

    def image_inputs(self, name=None):
        inputs = {"revision": self.run(["git", "rev-parse", "--verify", "HEAD"], label="server-revision").strip(),
                  "cargo_profile": self.env.get("AQ_IMAGE_CARGO_PROFILE", "ci-image")}
        inputs["cargo_features"] = self.env.get("AQ_IMAGE_CARGO_FEATURES", "")
        if name == "server-production":
            inputs["cargo_features"] = PRODUCTION_FEATURES
        return inputs

    def save_images(self, group, directory):
        """Build one group of this stack's images and save each with its identity."""
        self.work = Path(tempfile.mkdtemp(prefix="aq-handoff-"))
        self.base = self.work / "stack"
        self.logs = directory / "logs" / group
        self.logs.mkdir(parents=True)
        self.session = self.runtime.Session(self.logs / "images")
        try:
            if group == "worker":
                images = self.worker_images(self.runtime.verify_inputs())
            elif group in ("server", "server-production"):
                if group != self.server_name:
                    raise hs.ScenarioError(f"the {group} image needs a backend built for it")
                os.environ.update(self.stack_env())
                self.prepared = self.dev.prepare()
                images = {group: (self.prepared["AQ_SERVER_IMAGE"], self.server_image())}
            elif group == "graph":
                images = {"graph": self.graph_image()[:2]}
            else:
                raise hs.ScenarioError(f"unknown image group {group}")
            for name, (tag, image) in images.items():
                self.run(["docker", "save", "-o", str(directory / f"{name}.tar"), tag], label="save-" + name)
                (directory / f"{name}.json").write_text(json.dumps(
                    {"tag": tag, "image_id": image, "inputs": self.image_inputs(name)}))
        finally:
            (self.logs / "commands.json").write_text(json.dumps(hs.sanitize(self.identities()), indent=2) + "\n")
            shutil.rmtree(self.work, ignore_errors=True)

    def setup(self, defer):
        self.work = Path(tempfile.mkdtemp(prefix="aq-handoff-"))
        self.base = self.work / "stack"
        self.evidence = self.evidence or self.work / "evidence"
        self.logs = self.evidence / "logs"
        self.logs.mkdir(parents=True, exist_ok=True)
        defer(("remove the disposable stack, nodes and images", self.teardown))
        self.require_tools()
        inputs = self.runtime.verify_inputs()
        self.ids["worker_candidate"] = {key: inputs.get(key) for key in ("source_revision", "archive_sha256", "version")}
        for phase, action in (("images", lambda: self.build_images(inputs)),
                              ("extract-runtime", self.extract_runtime), ("stack-startup", self.start_stack),
                              ("seed", self.seed), ("configure-execution", self.configure_execution)):
            with self.timed(phase):
                action()
        self.ids["stack"]["images"] = self.compose("images", "--format", "json", label="stack-images")

    def require_tools(self):
        for tool in ("docker", "git"):
            if not shutil.which(tool):
                raise hs.ScenarioError(f"{tool} is not on PATH")
        socket = self.env.get("AQ_SANDBOX_SOCKET")
        if not socket or not os.path.exists(socket):
            raise hs.ScenarioError("AQ_SANDBOX_SOCKET names no socket: start scripts/ci-sandbox-socket first")
        self.socket = socket

    def build_images(self, inputs):
        self.session = self.runtime.Session(self.logs / "images")
        self.session.socket = self.socket
        images = {name: image for name, (_, image) in self.worker_images(inputs).items()}
        self.ids["images"] = images
        self.template_tag = f"{self.project}-{TEMPLATE_TARGET}:candidate"
        self.template = self.runtime.transfer_template(self.session, self.template_tag, images[TEMPLATE_TARGET])
        version = self.session.run(self.session.sandbox("run", "--rm", "--network", "none", "--entrypoint",
                                                        "/opt/aq/bin/claude", self.template["sandbox_image_id"],
                                                        "--version"), label="template-version").strip()
        if version != TEMPLATE_VERSION:
            raise hs.ScenarioError(f"the sandbox template reports {version!r}, not the handoff fixture")
        digests = self.session.run(self.session.sandbox("image", "inspect", "--format", "{{json .RepoDigests}}",
                                                        self.template["sandbox_image_id"]), label="template-digests")
        self.template["launch_image"], self.template["launch_digest"] = pinned_template(json.loads(digests or "null"))
        self.ids["sandbox_template"] = self.template
        self.ids["handoff_fixture_sha256"] = sha_file(ROOT / "scripts/handoff-fixture-agent.py")

    def worker_images(self, inputs):
        context = self.runtime.snapshot(self.work / "context")
        images = {}
        for target in (RUNTIME_TARGET, TEMPLATE_TARGET):
            tag = f"{self.project}-{target}:candidate"
            images[target] = tag, self.image(target, tag, lambda: self.session.run(
                ["docker", "build", "-f", str(context / self.runtime.DOCKERFILE), "--target", target,
                 *self.runtime.build_args(inputs), "-t", tag, str(context)], label="build-" + target))
        return images

    def server_image(self):
        inputs = self.image_inputs(self.server_name)
        features = ["--build-arg", f"CARGO_FEATURES={inputs['cargo_features']}"]
        return self.image(self.server_name, self.prepared["AQ_SERVER_IMAGE"], lambda: self.compose(
            "build", "--build-arg", f"CARGO_PROFILE={inputs['cargo_profile']}", "--build-arg",
            f"AQ_SOURCE_REVISION={inputs['revision']}", *features, "server", label="server-build", timeout=None))

    def graph_image(self):
        """The Graph revision the server's retained upstream contract names."""
        source, revision = graph_source((ROOT / "compose.dev.yaml").read_text(),
                                        json.loads((ROOT / GRAPH_MANIFEST).read_text()))
        tag = f"{self.project}-graph:{revision[:12]}"
        image = self.image("graph", tag, lambda: self.run(["docker", "build", "-t", tag, f"{source}#{revision}"],
                                                          label="graph-build", timeout=None))
        return tag, image, {"repository": source, "revision": revision}

    def extract_runtime(self):
        """Copy the node programs out of the runtime image and check them against its record."""
        image = f"{self.project}-{RUNTIME_TARGET}:candidate"
        container = self.session.run(["docker", "create", image], label="runtime-create").strip()
        self.session.containers.append(container)
        runtime = self.base / "runtime"
        runtime.mkdir(parents=True)
        for name, path in PROGRAMS.items():
            self.session.run(["docker", "cp", f"{container}:{path}", str(runtime / name)], label="copy-" + name)
        self.session.run(["docker", "cp", f"{container}:{GIT_RUNTIME}", str(runtime / "git-runtime")],
                         label="copy-git-runtime")
        self.session.run(["docker", "cp", f"{container}:{self.runtime.IDENTITY}", str(runtime / "identity.json")],
                         label="copy-identity")
        identity = json.loads((runtime / "identity.json").read_text())
        if identity.get("worker") != self.ids["worker_candidate"]:
            raise hs.ScenarioError("the runtime image records another worker candidate")
        self.ids["runtime_identity"] = identity
        self.ids["programs"] = verify_programs(identity, runtime)
        # profiled.py reads the result-local contract bodies from the pinned worker source.
        source = self.work / "worker-source"
        source.mkdir()
        subprocess.run(["tar", "-xzf", str(ROOT / "vendor/aq-worker-source.tar.gz"), "-C", str(source),
                        "crates/aq-agent-result-local/artifacts"], check=True)

    def start_stack(self):
        # This process drives one disposable stack: dev-stack.py reads the same environment.
        os.environ.update(self.stack_env())
        # The server's own refusal checks (target aq_refusal) in its log: an offer refused with 409
        # names no check on the wire (CI runs 50830312841 and 50836506442).
        logging = self.work / "compose.handoff.yaml"
        logging.write_text(f"services:\n  server:\n    environment:\n      RUST_LOG: {SERVER_LOG}\n")
        self.compose_overrides.append(logging)
        self.prepared = self.dev.prepare()
        inputs = self.image_inputs(self.server_name)
        self.ids["stack"] = {"project": self.project, "source_revision": inputs["revision"],
                             "cargo_profile": inputs["cargo_profile"], "cargo_features": inputs["cargo_features"],
                             "server_image_id": self.server_image()}
        # The caller may name a Graph image instead.
        graph = self.env.get("AQ_DEV_GRAPH_IMAGE")
        if not graph:
            graph, _, self.ids["stack"]["graph_source"] = self.graph_image()
        os.environ["AQ_DEV_GRAPH_IMAGE"] = graph
        self.ids["stack"]["graph_image"] = graph
        if self.publication:
            self.compose_overrides.append(self.publication.prepare(self.work))
        self.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "300", "postgres", "graph-db-init",
                     "aq-graph", "aq-git", "server", label="stack-up", timeout=600)

        def port(service, internal):
            return self.compose("port", service, str(internal), label=f"port-{service}").strip().rsplit(":", 1)[1]
        self.ports = {"AQ_DEV_ADMIN_PORT": port("server", 8080), "AQ_DEV_WORKER_PORT": port("server", 8081),
                      "AQ_DEV_GRAPH_PORT": port("aq-graph", 8741)}
        self.ports.update(AQ_DEV_SERVER_URL="http://127.0.0.1:" + self.ports["AQ_DEV_ADMIN_PORT"],
                          AQ_DEV_WORKER_URL="http://127.0.0.1:" + self.ports["AQ_DEV_WORKER_PORT"],
                          AQ_DEV_GRAPH_URL="http://127.0.0.1:" + self.ports["AQ_DEV_GRAPH_PORT"])
        os.environ.update(self.ports)
        self.prepared = self.dev.prepare()
        self.server, self.worker_url, self.graph = (self.ports["AQ_DEV_SERVER_URL"], self.ports["AQ_DEV_WORKER_URL"],
                                                    self.ports["AQ_DEV_GRAPH_URL"])
        if self.publication:
            with self.timed("forge-startup"):
                self.publication.start()

    def seed(self):
        """The disposable upstream with the plain base, the E0 seed and settlement."""
        self.seed_base = self.upstream_base(hs.BASES["plain"], "Recovery fixture base (plain)", create=True)
        os.environ.update(DEV_SCRATCH_REPO_URL=UPSTREAM, DEV_SCRATCH_LOCAL_REMOTE="1", DEV_SCRATCH_BASE_BRANCH="main",
                          DEV_SCRATCH_CREDENTIAL_REF="none")
        self.seeded = self.dev.seed()
        self.dev.enable_settlement()
        self.retire(self.dev.TASK, "E0 placeholder task, not part of the recovery test")

    def upstream_base(self, files, message, *, create=False):
        out = self.compose("exec", "-T", "aq-git", "sh", "-s", label="upstream-base",
                           input=base_script(files, message, create=create))
        oid = out.strip().splitlines()[-1] if out.strip() else ""
        if not re.fullmatch(r"[0-9a-f]{40}", oid):
            raise hs.ScenarioError("the upstream base commit was not created")
        return oid

    def descends(self, oid, ancestor):
        """Whether a repository of central aq-git holds commit `oid` with `ancestor` in its history."""
        out = self.compose("exec", "-T", "aq-git", "sh", "-c", DESCENDS, "descends", ancestor, oid,
                           label="descends", check=False)
        return out.strip().endswith("yes")

    def upstream(self, *args, label, check=True):
        return self.compose("exec", "-T", "aq-git", "git", "--git-dir", UPSTREAM, *args, label=label, check=check,
                            quiet=True)

    def configure_execution(self):
        """scripts/profiled.py with the copied runtime, then import the disposable login."""
        os.environ.update(FIXTURE_ENVIRONMENT)
        worker = self.base / "worker"
        worker.mkdir(parents=True, exist_ok=True)
        (worker / "node.json").write_text(json.dumps(node_document(self.socket, self.template["launch_image"],
                                                                   self.template["launch_digest"])))
        config = self.base / "node/config"
        config.mkdir(parents=True, exist_ok=True)
        # Service machines are allowed through allow_enrolled_nodes; the seed node fills the list.
        (config / "worker.toml").write_text(f'node_id = "{self.seeded["node_id"]}"\n')
        self.profiled("source")
        self.profiled("configure")
        self.ids["template_state_dir"] = str(template_state_dir(config / "native.json", self.base))
        self.ids["presence_qualification"] = presence_qualification(config / "native.json")
        os.environ.update(AQ_DEV_INTELLIGENCE_FILE=str(self.base / "intelligence.toml"),
                          AQ_DEV_REPLACE_OPERATOR_SECTION="1")
        self.prepared = self.dev.prepare()
        # The [result_media] section names a private 0700 root that the server opens at startup and
        # never creates; without it the recreated server exits (demo.sh profiled runs `media` first).
        self.compose("exec", "-T", "server", "sh", "-eu", label="result-media-root",
                     input=media_root_script(media_root(self.base / "intelligence.toml")))
        self.compose("up", "-d", "--no-build", "--force-recreate", "--wait", "--wait-timeout", "300", "server",
                     label="server-with-execution")
        self.import_login()
        self.fixture_documents()
        self.profiled("apply")
        self.profiled("observe")
        self.configured = True

    def default_role(self):
        return FIXTURE_ENVIRONMENT["AQ_STACK_DEFAULT_ROLE"]

    def default_intelligence(self):
        return FIXTURE_ENVIRONMENT["AQ_STACK_DEFAULT_INTELLIGENCE"]

    def fixture_documents(self):
        """The Settings documents that run the project's tasks on the fixture harness: the
        server's sandbox execution profile and developer role, renamed and pointed at it."""
        for kind, source, (target, edits) in FIXTURE_DOCUMENTS:
            markdown = self.http(f"{self.server}/api/settings/{kind}/{source}")[1]["markdown"]
            for old, new in edits:
                if old not in markdown:
                    raise hs.ScenarioError(f"the server's {kind} document {source!r} has no {old!r}")
                markdown = markdown.replace(old, new)
            self.http(f"{self.server}/api/settings/{kind}/{target}",
                      {"markdown": markdown, "expected_revision": "0", "operation_id": str(uuid.uuid4())},
                      method="PUT")
        self.ids["fixture_documents"] = [target for _, _, (target, _) in FIXTURE_DOCUMENTS]

    def profiled(self, command):
        out = self.run(["python3", str(ROOT / "scripts/profiled.py"), command], label="profiled-" + command)
        return json.loads(out) if out.strip().startswith("{") else out

    login_database = "agent_q"
    login_secret = "postgres_password"

    def import_login(self):
        """Disposable login material, generated here and passed on stdin only (as demo.sh import-login)."""
        token = "aq-handoff-disposable-" + secrets.token_hex(24)
        base = "/var/lib/aq/credentials/owner-claude-subscription"
        self.compose("exec", "-T", "server", "sh", "-ec", f"umask 077; mkdir -p {base.rsplit('/', 1)[0]}; "
                     f"cat > {base}.tmp; mv {base}.tmp {base}", label="login-base", input=token + "\n", secret=True)
        self.compose("up", "-d", "--no-build", "--force-recreate", "--wait", "--wait-timeout", "300", "server",
                     label="server-with-login")
        staged = "/var/lib/aq/.login-import"
        self.compose("exec", "-T", "server", "sh", "-ec", f"umask 077; cat > {staged}", label="login-stage",
                     input=token + "\n", secret=True)
        self.compose("exec", "-T", "server", "sh", "-ec",
                     f"trap 'rm -f {staged}' EXIT; export PGPASSWORD=\"$(cat /run/secrets/{self.login_secret})\" "
                     f"DATABASE_URL=postgres://{self.login_database}@postgres:5432/{self.login_database}; vault=/vault; "
                     "if test -f /vault/settlement/config.toml; then vault=/vault/settlement; fi; "
                     f"aq-server import-login --vault \"$vault\" --credential owner-claude-subscription@2 "
                     f"--revision 1 --source {staged}", label="login-import")

    def refresh_sources(self):
        """D1 named-ref sources need a fresh central fetch and availability observation."""
        if not self.configured or time.monotonic() - self.last_sync < SYNC_EVERY_S:
            return
        self.last_sync = time.monotonic()
        try:
            self.profiled("sync")
            self.profiled("observe")
        except hs.ScenarioError:
            pass
        for project in (self.publication.projects.values() if self.publication else ()):
            self.publication.sync(project)

    # Graph -------------------------------------------------------------

    def graph_url(self, path, workspace=None):
        return f"{self.graph}/v1/workspaces/{workspace or self.dev.WORKSPACE}{path}"

    def graph_token(self):
        return (self.base / "secrets/graph_token").read_text().strip()

    def mutate(self, key, reason, operations, workspace=None):
        return self.http(self.graph_url("/mutations", workspace), {"idempotency_key": key, "reason": reason,
                                                                  "operations": operations},
                         token=self.graph_token())[1]

    def retire(self, task, reason):
        workspace = self.task_workspaces.get(task)
        _, node = self.http(self.graph_url(f"/nodes/{task}", workspace), token=self.graph_token())
        node = node.get("node", node)
        self.mutate("retire-" + task, "two-worker recovery: " + reason, workspace=workspace, operations=[
            {"op": "update_node", "id": task, "expected_version": node["version"],
             "patch": {"retired": True, "retirement_reason": reason}}])

    # Backend interface: fixtures ---------------------------------------

    def repository(self, kind):
        """The upstream's main replaced by a base of `kind`, then fetched centrally. `published` is the
        fake forge's repository of a project registered through the dashboard route (X7d), its main
        replaced by the `settled` base: its result is delivered by pull request, not fast-forward."""
        if kind == "published":
            return self.published_repository()
        oid = self.seed_base if kind == "plain" and self.seed_base else self.upstream_base(
            hs.BASES[kind], f"Recovery fixture base ({kind})")
        self.seed_base = None
        self.last_sync = 0.0
        self.refresh_sources()
        return hs.Repository(UPSTREAM, None, {"base": oid},
                             {"kind": kind, "edit": hs.PLAIN_EDIT, "edit_digest": hs.tree_digest(hs.PLAIN_EDIT)})

    def worker(self, name):
        if name in self.nodes:
            return self.nodes[name].record
        home = self.work / "nodes" / name
        runtime_root = Path(tempfile.mkdtemp(prefix="aqh-"))
        self.runtime_roots.append(runtime_root)
        home.mkdir(parents=True, mode=0o700)
        node = Node(name, home, runtime_root)
        check_socket_paths(runtime_root, node.profile)
        code = self.http(self.server + "/api/enrollments", {})[1]["code"]
        runtime = self.base / "runtime"
        self.run([str(runtime / "aq-worker"), "service", "enroll", "--profile", node.profile, "--server",
                  self.worker_url, "--nodes", str(self.slots), "--name", "handoff-" + name, "--machine-key", "handoff-" + name,
                  "--native-template", str(self.base / "node/config/native.json"),
                  "--aq-git", str(runtime / "aq-git"), "--git-executable", str(runtime / "git-runtime/bin/git")],
                 label=f"enroll-{name}", input=code + "\n", env=node.env)
        # Enrollment always writes shutdown_grace_ms; a graceful stop may use all of it.
        node.grace_ms = service_grace_ms((node.config_dir / "service.toml").read_text())
        slot = node.slot_worker()
        node.credential = slot["credential"]
        node.record = {"name": name, "node_id": slot["node_id"], "store": str(node.state_root)}
        self.nodes[name] = node
        return node.record

    def store(self, worker):
        return worker["store"]

    def task(self, repo, title, blocked_by=None):
        task = str(uuid.uuid4())
        operations = [{"op": "create_node", "id": task, "kind": "task", "task_state": "active", "title": title,
                       "body": "Two-worker recovery fixture task: the deterministic fixture agent edits the file it "
                               "is given.", "acceptance_criteria": "The fixture agent concludes."}]
        if blocked_by:
            operations.append({"op": "add_edge", "source": blocked_by, "target": task,
                               "edge_type": "blocks", "description": "ordering only"})
        facts = repo.facts if repo is not None and repo.facts else {}
        workspace = facts.get("workspace")
        self.mutate("task-" + task, "two-worker recovery fixture", operations, workspace=workspace)
        self.task_workspaces[task] = workspace
        self.task_projects[task] = facts.get("project")
        self.seen[task] = []
        return task

    # Backend interface: nodes ------------------------------------------

    def start(self, worker):
        node = self.nodes[worker["name"]]
        if node.process and node.process.poll() is None:
            return
        runtime = self.base / "runtime"
        node.log = (self.logs / f"node-{node.name}.log").open("ab")
        env = {**self.env, **node.env, "RUST_LOG": "info",
               "PATH": f"{runtime}:{runtime / 'git-runtime/bin'}:{self.env.get('PATH', os.defpath)}"}
        node.process = subprocess.Popen([str(runtime / "aq-worker"), "run", "--service-config",
                                         str(node.config_dir / "service.toml")],
                                        env=env, stdout=node.log, stderr=subprocess.STDOUT, start_new_session=True)

    def stop(self, worker):
        with self.timed("stop: " + worker["name"]):
            node = self.nodes.get(worker["name"])
            if node and node.process and node.process.poll() is None:
                node.process.send_signal(signal.SIGTERM)
                try:
                    node.process.wait(timeout=stop_wait_s(node.grace_ms))
                except subprocess.TimeoutExpired:
                    node.process.kill()
                    node.process.wait(timeout=30)
                    raise hs.ScenarioError(f"{node.name} did not stop within its {node.grace_ms} ms grace "
                                           f"and {STOP_MARGIN_S} s stop margin")

    def attempt_rows(self, task):
        return self.rows("SELECT json_build_object('attempt_id', a.attempt_id, 'node', a.node_id, "
                         "'started', EXISTS(SELECT 1 FROM profiled_phase_execution_grants g "
                         "WHERE g.attempt_id = a.attempt_id) OR EXISTS(SELECT 1 FROM profiled_started_receipts r "
                         "WHERE r.attempt_id = a.attempt_id), 'base', (SELECT convert_from(e.request_bytes, 'UTF8') "
                         "FROM profiled_launch_source_exports l JOIN profiled_source_exports e USING (operation_id) "
                         "WHERE l.attempt_id = a.attempt_id)) FROM execution_attempts a WHERE a.task_id = :'p0'",
                         task, label="attempts")

    def observe_attempts(self, task):
        """Records the task's started attempts in the order they were first seen. An attempt that
        lost the offer race at proposal or accept (409) never started: the server arbitrated it,
        it is not a duplicate."""
        rows = self.attempt_rows(task)
        known = self.seen.setdefault(task, [])
        for row in rows:
            if row["started"] and row["attempt_id"] not in known:
                known.append(row["attempt_id"])
        return rows

    def wait_running(self, task, worker):
        def running():
            rows = self.observe_attempts(task)
            for row in rows:
                if row["node"] == worker["node_id"] and row["started"] and row["base"]:
                    return {"attempt_id": row["attempt_id"], "node": row["node"], "task": task,
                            "base": export_base(row["base"])}
            # Not yet: what the server holds for the task, for the timeout message.
            seen = [{"attempt_id": r["attempt_id"], "node": r["node"], "started": r["started"],
                     "exported": bool(r["base"])} for r in rows]
            refusals = self.rows("SELECT refusal FROM task_offer_refusals WHERE task_id = :'p0'", task,
                                 label="task-refusals")
            # A node that never registered gets no offers (its log names the cause).
            registered = self.rows("SELECT to_json(state -> 'identity' IS NOT NULL) FROM execution_nodes "
                                   "WHERE node_id = :'p0'", worker["node_id"], label="node-registered")
            raise hs.ScenarioError(f"attempts so far: {json.dumps(seen)}; offer refusals: {json.dumps(refusals)}; "
                                   f"{worker['name']} registered: {json.dumps(registered[0] if registered else None)}; "
                                   f"inventory: {json.dumps(self.inventory(worker))}; "
                                   f"admission: {json.dumps(self.admission(task))[:1500]}")
        return self.wait(f"task {task} running on {worker['name']}", running, RUNNING_S)

    def inventory(self, worker):
        """The node's committed inventory snapshot: a poll without a current one is refused."""
        return self.rows("SELECT json_build_object('boot_id', boot_id, 'sequence', sequence, "
                         "'expires_at_ms', snapshot -> 'expires_at_ms') FROM intelligence_node_snapshots "
                         "WHERE node_id = :'p0'", worker["node_id"], label="node-inventory")

    def admission(self, task):
        """task.admission.inspect: the owner's read of why a task is or is not offered."""
        try:
            project = (self.task_projects.get(task) or {}).get("project_id") or self.dev.PROJECT
            return self.http(f"{self.server}/api/human/projects/{project}/tasks/{task}/admission",
                             expected=None)
        except OSError as error:
            return f"unreadable: {error}"

    def eligible(self, task):
        _, ready = self.http(self.graph_url("/ready", self.task_workspaces.get(task)), token=self.graph_token())
        return task in {item["id"] for item in ready.get("items", [])}

    def sandbox_observation(self):
        """The fixture's observation file in the one running sandbox."""
        sandbox = ["docker", "--host", "unix://" + self.socket]
        running = self.run([*sandbox, "ps", "-q"], label="sandbox-ps").split()
        for container in running:
            out = self.run([*sandbox, "exec", container, "cat", OBSERVATION], label="sandbox-observation",
                           check=False)
            if out.strip().startswith("{"):
                return json.loads(out)
        return None

    def checkpoint(self, attempt, files):
        def recorded():
            seen = self.sandbox_observation()
            if seen and seen.get("phase") == "first" and seen.get("checkpoint"):
                return seen
            raise hs.ScenarioError(f"fixture observation so far: {json.dumps(seen, sort_keys=True)}")
        seen = self.wait("the fixture's first checkpoint", recorded, RUNNING_S)
        if seen.get("edit_digest") != hs.tree_digest(files):
            raise hs.ScenarioError("the fixture checkpointed another edit than the test expects")
        return {"oid": seen["checkpoint"]}

    def machine_action(self, worker, kind, payload=None):
        """An owner action (POST /api/v1/actions) on the node's machine. `worker.stop` makes the
        server record an `owner_stop` handoff for each attempt the machine runs; the node's next
        control reply carries it, and the node stops the agent and reports the attempt's result."""
        operation, machine = str(uuid.uuid4()), "handoff-" + worker["name"]
        generation = self.generations.get(machine, 1)
        _, body = self.http(f"{self.server}/api/v1/actions", {
            "operation_id": operation, "kind": kind, "expected_versions": {},
            "subject": {"type": "machine", "id": machine},
            "payload": {"operation_id": operation, "machine": machine,
                        **({"expected_generation": str(generation)} if payload is None else payload)}},
            expected=(200, 201, 202))
        self.generations[machine] = generation + 1
        return body

    def graceful_stop(self, worker, attempt):
        # aq-worker #333 (P20): a service stop no longer stops a running agent. It leaves it for
        # re-adoption and posts no handoff, so SIGTERM alone hands nothing off. The owner's stop is
        # the handoff; the node service then stops gracefully with nothing left running.
        self.machine_action(worker, "worker.stop")

        def recorded():
            rows = self.rows(
                "SELECT json_build_object('reason', h.reason, 'node_id', h.node_id, "
                "'report_id', r.report_id, 'checkpoint_oid', t.manifest #>> '{checkpoint,hex}') "
                "FROM attempt_handoffs h JOIN profiled_result_heads r USING (attempt_id) "
                "JOIN profiled_result_reports p USING (attempt_id, report_id) "
                "CROSS JOIN LATERAL jsonb_array_elements_text("
                "convert_from(p.report_bytes, 'UTF8')::jsonb -> 'source_receipt_ids') "
                "WITH ORDINALITY AS source(id, position) "
                "JOIN source_transfers t ON t.import_operation_id = source.id::uuid "
                "WHERE h.attempt_id = :'p0' AND t.attempt_id = h.attempt_id AND t.node_id = h.node_id "
                "AND t.state = 'retained' AND t.central_receipt IS NOT NULL "
                "ORDER BY source.position LIMIT 1", attempt["attempt_id"], label="handoff-row")
            if rows:
                return rows[0]
            # Not yet: name which part of the evidence is still missing for the timeout message.
            raise hs.ScenarioError("handoff evidence so far: " + json.dumps(self.handoff_state(attempt), sort_keys=True))
        found = self.wait("the handoff and the predecessor's retained result checkpoint", recorded, HANDOFF_S)
        self.stop(worker)
        # Later cases start this node again; the owner lets its machine take work.
        self.machine_action(worker, "worker.start")
        return found

    def handoff_state(self, attempt):
        """The parts graceful_stop's evidence query joins, each on its own."""
        rows = self.rows(
            "SELECT json_build_object("
            "'holds_task', (SELECT holds_task FROM execution_attempts WHERE attempt_id = :'p0'), "
            "'handoff', (SELECT reason FROM attempt_handoffs WHERE attempt_id = :'p0'), "
            "'result_head', (SELECT report_id FROM profiled_result_heads WHERE attempt_id = :'p0'), "
            "'source_receipt_ids', (SELECT convert_from(p.report_bytes, 'UTF8')::jsonb -> 'source_receipt_ids' "
            "FROM profiled_result_heads r JOIN profiled_result_reports p USING (attempt_id, report_id) "
            "WHERE r.attempt_id = :'p0'), "
            "'transfers', (SELECT coalesce(json_agg(json_build_object('import_operation_id', import_operation_id, "
            "'state', state, 'central_receipt', central_receipt IS NOT NULL, "
            "'checkpoint', manifest #>> '{checkpoint,hex}') ORDER BY created_at), '[]') "
            "FROM source_transfers WHERE attempt_id = :'p0'))", attempt["attempt_id"], label="handoff-state")
        return rows[0] if rows else {}

    def handoff(self, attempt):
        rows = self.rows("SELECT row_to_json(h) FROM (SELECT reason, node_id, candidate_oid, candidate_operation_id, "
                         "note_comment_id FROM attempt_handoffs WHERE attempt_id = :'p0') h", attempt["attempt_id"],
                         label="handoff")
        return rows[0] if rows else {}

    def settled_file(self, name):
        out = self.upstream("show", f"main:{name}", label="upstream-show", check=False)
        return out or None

    def workspace_digest(self, attempt, files):
        """What the successor found, as it recorded it in resumed.txt of its settled result."""
        self.finish(attempt)
        text = self.settled_file("resumed.txt") or ""
        found = re.fullmatch(r"resumed from edit ([0-9a-f]{64})\n", text)
        return found[1] if found else None

    def finish(self, attempt, published=True):
        def done():
            rows = self.rows("SELECT json_build_object('result', EXISTS(SELECT 1 FROM profiled_result_heads "
                             "WHERE attempt_id = :'p0'))", attempt["attempt_id"], label="result")
            if not rows or not rows[0]["result"]:
                return None
            return True if not published else (self.settlements(attempt["task"]) or None)
        self.wait(f"attempt {attempt['attempt_id']} to finish" + (" and settle" if published else ""), done,
                  SETTLE_S)

    def settlements(self, task):
        rows = self.rows("SELECT json_build_object('report_id', s.report_id, 'attempt_id', s.attempt_id, "
                         "'disposition', s.disposition, 'oid', d.evidence #>> '{source_head,oid}') "
                         "FROM profiled_auto_settlements s JOIN execution_attempts a USING (attempt_id) "
                         "LEFT JOIN profiled_delivery_evidence d ON d.attempt_id = s.attempt_id AND d.state = 'published' "
                         "WHERE a.task_id = :'p0' AND s.disposition = 'confirmed' "
                         "ORDER BY s.report_id", task, label="settlements")
        for row in rows:
            if not re.fullmatch(r"[0-9a-f]{40}", row["oid"] or ""):
                raise hs.ScenarioError("confirmed settlement has no recorded publication head")
        return rows

    def attempts(self, task):
        self.observe_attempts(task)
        return list(self.seen[task])

    # Backend interface: fault cases ------------------------------------

    def retire_task(self, task):
        self.retire(task, "two-worker recovery case finished")

    def block_upstream(self):
        """Take the disposable D1 upstream offline: aq-git's pushes fail until it is restored."""
        self.compose("exec", "-T", "aq-git", "sh", "-ec", f'test -d {UPSTREAM}.offline || mv {UPSTREAM} {UPSTREAM}.offline',
                     label="upstream-offline")

    def restore_upstream(self):
        self.compose("exec", "-T", "aq-git", "sh", "-ec",
                     f'test ! -d {UPSTREAM}.offline || mv {UPSTREAM}.offline {UPSTREAM}', label="upstream-online")

    # Backend interface: production publication (X7d) -----------------

    def published_repository(self):
        """The fake forge's repository, registered once as a dashboard project, its main replaced by
        the `settled` base and fetched centrally. Registration reads the default branch from the
        forge, so main exists first."""
        if not self.publication:
            raise hs.ScenarioError("the published repository needs the fake forge (case fixture `forge`)")
        oid = self.publication.seed(PUBLISHED, hs.BASES["settled"], "Recovery fixture base (published)")
        project = self.publication.register(PUBLISHED)
        if not self.publication.sync(project):
            raise hs.ScenarioError("central aq-git could not fetch the published repository's main")
        return hs.Repository(f"https://github.com/{hp.FORGE_OWNER}/{PUBLISHED}.git", None, {"base": oid},
                             {"kind": "published", "project": project, "workspace": project["workspace"]})

    def upstream_mode(self, mode, once=False):
        """The fake forge's git transport: online, offline (nothing lands) or lost_reply (a push lands,
        its reply is lost). A property of the disposable upstream; the server is not touched."""
        return self.publication.mode(mode, once)

    def project_of(self, task):
        project = self.task_projects.get(task)
        if not project:
            raise hs.ScenarioError(f"task {task} is not in a forge project")
        return project

    def publication_state(self, task, attempt):
        """What the forge and result.publication.show report for the task's result."""
        project = self.project_of(task)
        ref = f"refs/heads/aq/{task}"
        events = self.publication.events()
        refs = self.publication.refs(PUBLISHED)
        pulls = [p for p in self.publication.pulls(PUBLISHED) if p["head"]["ref"] == f"aq/{task}"]
        status, shown = self.publication.show(project, attempt)
        full = f"{hp.FORGE_OWNER}/{PUBLISHED}"
        attempted = [e for e in events if e.get("event") == "git" and e.get("path", "").startswith(f"/{full}")
                     and "git-receive-pack" in (e.get("path", "") + e.get("query", ""))]
        return {"branch": refs.get(ref), "main": refs.get("refs/heads/main"),
                "landed": hp.landed_pushes(events, PUBLISHED, ref), "push_requests": len(attempted),
                "dropped_push_requests": len([e for e in attempted if e.get("mode") == "offline"]),
                "pulls": [{"number": p["number"], "state": p["state"], "merged": p["merged"],
                           "merge_commit_sha": p["merge_commit_sha"], "head": p["head"]["sha"]} for p in pulls],
                "show_status": status, "show": shown,
                "operations": hp.publication_operations(shown if isinstance(shown, dict) else {})}

    def wait_publication_attempted(self, task, attempt):
        """Delivery tried to push the result while the forge was offline: a dropped push request."""
        def attempted():
            state = self.publication_state(task, attempt)
            if state["dropped_push_requests"]:
                return state
            raise hs.ScenarioError("publication so far: " + json.dumps(hs.sanitize(state))[:1500])
        return self.wait(f"delivery to push task {task} to the offline forge", attempted, SETTLE_S)

    def wait_landed(self, task, attempt):
        def landed():
            state = self.publication_state(task, attempt)
            if state["landed"]:
                return state
            raise hs.ScenarioError("publication so far: " + json.dumps(hs.sanitize(state))[:1500])
        return self.wait(f"the push of task {task} to land on the forge", landed, SETTLE_S)

    def settled(self, task):
        """Confirmed settlements of the task's result, whatever the delivery mode."""
        return self.rows("SELECT json_build_object('report_id', s.report_id, 'attempt_id', s.attempt_id, "
                         "'disposition', s.disposition) FROM profiled_auto_settlements s "
                         "JOIN execution_attempts a USING (attempt_id) "
                         "WHERE a.task_id = :'p0' AND s.disposition = 'confirmed' ORDER BY s.report_id", task,
                         label="forge-settlements")

    def wait_settled(self, task, seconds=SETTLE_S):
        return self.wait(f"task {task} to settle", lambda: self.settled(task) or None, seconds)

    def recover_unlanded(self, task, attempt):
        """After the forge is back: the host's automatic re-send of a push proven not landed, or else
        (once the publication is held) the owner's result.publication.redispatch."""
        def resent():
            state = self.publication_state(task, attempt)
            return state if state["landed"] else None
        try:
            state = self.wait(f"the automatic re-send of task {task}", resent, AUTOMATIC_RESEND_S)
            return {"path": "automatic", "state": state}
        except hs.ScenarioError as error:
            before = self.publication_state(task, attempt)
            if before["landed"]:
                return {"path": "automatic", "state": before}
            project = self.project_of(task)
            status, receipt = self.publication.redispatch(project, attempt)
            if status not in (200, 201):
                raise hs.ScenarioError(f"no automatic re-send ({error}) and result.publication.redispatch "
                                       f"answered {status}: {json.dumps(hs.sanitize(receipt))[:800]}") from error
            state = self.wait(f"the redispatched push of task {task} to land", resent, SETTLE_S)
            return {"path": "redispatch", "receipt": receipt, "state": state}

    def reconcile_publication(self, task, attempt, operation_id=None):
        """The owner's result.publication.reconcile of the result's latest publication operation.

        With `operation_id`, one request (a repeat returns that operation's receipt). Without, as the
        recovery procedure says: each request a new operation ID, again after a `held` observation
        (the publication still in flight), until one records it as `published`. Every request and
        answer is kept in the evidence."""
        project = self.project_of(task)
        tried = self.ids.setdefault("forge", {}).setdefault("reconciles", [])

        def reconciled():
            state = self.publication_state(task, attempt)
            if not state["operations"]:
                raise hs.ScenarioError("no publication operation yet: " + json.dumps(hs.sanitize(state))[:1500])
            target, ours = state["operations"][-1], operation_id or str(uuid.uuid4())
            status, receipt = self.publication.reconcile(project, attempt, target, ours)
            found = {"status": status, "receipt": receipt, "operation_id": ours, "publication_operation_id": target}
            tried.append(hs.sanitize({**found, "at": hs.utc(), "task": task}))
            observation = (receipt or {}).get("observation") if isinstance(receipt, dict) else None
            if status in (200, 201) and (operation_id or (observation or {}).get("state") == "published"):
                return found
            raise hs.ScenarioError(f"reconcile answered {status}: {json.dumps(hs.sanitize(receipt))[:800]}")
        return self.wait(f"result.publication.reconcile of task {task}", reconciled, SETTLE_S)

    def grant(self, attempt, worker):
        node = self.nodes[worker["name"]]
        status, body = self.http(f"{self.worker_url}/v1/git/grants/{attempt['attempt_id']}", token=node.credential,
                                 expected=None)
        body = body if isinstance(body, dict) else {}
        return {"status": status, "code": body.get("code") or body.get("error"),
                "diagnostic": body.get("message") or body.get("detail") or body}

    def revoke(self, worker):
        # A service machine's node is revoked with its machine (409 machine_node otherwise); the
        # revoked machine has this case's node only. worker.revoke takes no generation.
        self.machine_action(worker, "worker.revoke", payload={})

    def remove_sandboxes(self, worker):
        """A revoked node cannot be told to stop its agent, and a service stop leaves the agent
        running for re-adoption (aq-worker P20). Nothing will re-adopt it, so remove the node's
        sandboxes by the worker's own node label."""
        sandbox = ["docker", "--host", "unix://" + self.socket]
        owned = [*sandbox, "ps", "-aq", "--filter", "label=aq.node=" + worker["node_id"]]
        left = self.run(owned, label="revoked-sandboxes").split()
        if left:
            self.run([*sandbox, "rm", "-f", *left], label="revoked-sandboxes-rm")
        if self.run(owned, label="revoked-sandboxes-left").split():
            raise hs.ScenarioError(f"{worker['name']} sandboxes remain after removal")

    def withhold_candidate(self):
        self.compose("stop", "aq-git", label="aq-git-stop")

    def restore_candidate(self):
        self.compose("start", "aq-git", label="aq-git-start")

    def wait_hold(self, task):
        """The task's offer refusal while central aq-git is down: the initial composition hold
        (source_observation, git_service_unavailable) or the X7b handoff hold."""
        def held():
            rows = self.rows("SELECT refusal FROM task_offer_refusals WHERE task_id = :'p0'", task, label="hold")
            return next((r for r in rows if r.get("code") in ("source_observation", "handoff_candidate_not_ready")),
                        None)
        return self.wait(f"the handoff hold of task {task}", held, HANDOFF_S)

    # Measurements --------------------------------------------------------

    def transfers(self, task):
        rows = self.rows("SELECT json_build_object('source_exports', count(*), 'bytes', coalesce(sum(e.charged_bytes), 0)) "
                         "FROM profiled_launch_source_exports l JOIN profiled_source_exports e USING (operation_id) "
                         "JOIN execution_attempts a ON a.attempt_id = l.attempt_id WHERE a.task_id = :'p0'", task,
                         label="transfers")
        return rows[0] if rows else {}

    def receipts(self, task):
        rows = self.rows("SELECT to_json(count(*)) FROM profiled_result_heads r JOIN execution_attempts a "
                         "USING (attempt_id) WHERE a.task_id = :'p0'", task, label="receipts")
        return rows[0] if rows else 0

    def store_bytes(self, worker):
        return hs.directory_bytes(worker["store"])

    def peak_memory(self, worker):
        return self.nodes[worker["name"]].peak_rss

    # Evidence and teardown ----------------------------------------------

    def identities(self):
        return {**self.ids, "commands": self.commands, "image_commands": self.session.commands if self.session else []}

    def diagnostics(self, case):
        found = {"nodes": {}}
        for name, node in self.nodes.items():
            log = self.logs / f"node-{name}.log"
            found["nodes"][name] = {"running": bool(node.process and node.process.poll() is None),
                                    "log_tail": log.read_text(errors="replace")[-4000:] if log.exists() else None}
        try:
            log = re.sub(r"\x1b\[[0-9;]*m", "", self.compose("logs", "--no-color", "server",
                                                             label=f"server-log-{case}", check=False))
            found["server_log_tail"] = log[-6000:]
            # Distinct refusal checks the server logged (one line each, without the timestamp), and
            # the reason of each native control refusal: the node only sees a redacted 409 `conflict`.
            found["server_refusals"] = sorted({line.split("Z ", 1)[-1][:400] for line in log.splitlines()
                                               if "aq_refusal" in line
                                               or "native control request refused" in line})[:20]
            found["handoffs"] = self.rows("SELECT row_to_json(h) FROM attempt_handoffs h", label="all-handoffs")
            found["refusals"] = self.rows("SELECT row_to_json(r) FROM task_offer_refusals r", label="all-refusals")
            # The server's own refusal checks (target aq_refusal), from the owner's platform diagnostics ring.
            _, platform = self.http(self.server + "/api/platform/diagnostics", expected=None)
            lines = ((platform or {}).get("server_log") or {}).get("lines") or [] if isinstance(platform, dict) else []
            found["refusal_log"] = sorted({f"{line.get('target')}: {line.get('text')}" for line in lines
                                           if line.get("target") != "aq_server::profiled_execution::control_api"})[:20]
            found["refusal_log_lines"] = len(lines)
        except (hs.ScenarioError, OSError, subprocess.SubprocessError, ValueError) as error:
            found["error"] = str(error)
        return found

    def teardown(self):
        errors = []
        for node in self.nodes.values():
            try:
                self.stop(node.record)
            except (hs.ScenarioError, OSError) as error:
                errors.append(str(error))
            if node.log:
                node.log.close()
        if self.prepared:
            self.compose("logs", "--no-color", "--tail", "400", label="stack-logs", check=False)
            try:
                self.compose("down", "-v", "--remove-orphans", label="stack-down")
            except (hs.ScenarioError, OSError, subprocess.SubprocessError) as error:
                errors.append(str(error))
            left = self.run(["docker", "ps", "-aq", "--filter", "label=com.docker.compose.project=" + self.project],
                            label="stack-left", check=False).split()
            if left:
                errors.append(f"{len(left)} stack containers remain")
        if self.session:
            report = self.session.cleanup()
            self.ids["cleanup"] = report
            if report.get("sandbox_cleanup_error"):
                errors.append(report["sandbox_cleanup_error"])
            if report.get("sandbox_containers_remaining"):
                errors.append(f"{report['sandbox_containers_remaining']} sandbox containers remain: "
                              + ", ".join(report["sandbox_container_ids_remaining"]))
        shutil.rmtree(self.work, ignore_errors=True)
        for root in self.runtime_roots:
            shutil.rmtree(root, ignore_errors=True)
        if errors:
            raise hs.ScenarioError("; ".join(errors))


if __name__ == "__main__":
    # Build one group of images for a later AQ_HANDOFF_IMAGES_DIR: worker, server, server-production
    # (the release features, for the X7d publication cases) or graph.
    ImageBackend(publication=sys.argv[1] == "server-production").save_images(sys.argv[1], Path(sys.argv[2]))
