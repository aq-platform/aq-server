"""Production publication path of the two-worker recovery test (Git workspaces X7d).

The X7 cases run the stack's seed project with D1 fast-forward delivery, which
writes no delivery grant and no pushed-result row, so the retained-publication
recovery commands have nothing to act on. The X7d cases instead deliver
through the path production uses: a project the owner registers through the
dashboard route (`POST /api/repositories/projects`, GitHub App profile
`aq-github-app`), whose result central aq-git pushes to `refs/heads/aq/<task>`
on `https://github.com/<owner>/<name>.git`, followed by a pull request that the
delivery playbook opens and merges.

github.com is the disposable fake forge (scripts/handoff_forge.py), a Compose
service of this stack only:

- it answers on the stack network as `github.com` (a network alias) with a
  certificate from a CA generated for this run; central aq-git's container
  trusts that CA through its system CA bundle, a read-only mount;
- the server reaches its API at the Enterprise-style base `FORGE_API`, which
  `[delivery.github].api_base` and `[onboarding].github_api_url` name;
- the GitHub App key is an RSA key generated for this run; the forge issues
  installation tokens and checks them on every git request.

Only the vault, Compose and Settings of this disposable stack change. The
server, aq-git and the recovery commands are the released ones.
"""
import hashlib
import json
from pathlib import Path
import re
import subprocess
import time
import uuid

import handoff_scenarios as hs
import handoff_forge

FORGE_OWNER = "aq-fixture"
FORGE_APP_ID = 4243
FORGE_INSTALLATION = 4242
FORGE_API = "http://forge:8080/api/v3"
FORGE_CONTROL_PORT = 8099
# Shared by the server (writer) and central aq-git (reader): GitHub App grants, mode 0700.
GRANTS = "/run/aq-project-grants"
APP_KEY = "/run/aq-forge/app.pem"
CA_BUNDLE = "/etc/ssl/certs/ca-certificates.crt"
# aq-git's own credential map, in its state directory (dev-git-supervisor.sh passes no override).
AQ_GIT_PROFILES = "/var/lib/aq/git/credential_profiles.json"
APP_PROFILE = "aq-github-app"
TARGET = "refs/heads/main"
REGISTER_S = 300
# Settings key the delivery playbook reads (aq-playbook-authoring scoped_settings).
REQUIRED_CHECKS = "project.{project}.delivery.required_checks"


def derived(operation_id, purpose):
    """aq_delivery::repository_onboarding::create::derived: the IDs a registration names."""
    data = bytearray(hashlib.sha256(f"project.create:{operation_id}:{purpose}".encode()).digest()[:16])
    data[6] = (data[6] & 0x0F) | 0x40
    data[8] = (data[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(data)))


def vault_sections(token_dir=GRANTS, key=APP_KEY, owner=FORGE_OWNER):
    """The server vault's GitHub App delivery and onboarding tables for the fake forge."""
    return ("\n[onboarding]\n"
            f'github_api_url = "{FORGE_API}"\n'
            f'github_app_token_dir = "{token_dir}"\n'
            "\n[delivery]\n"
            'git_http_socket = "/run/aq-git/git-http.sock"\n'
            "\n[delivery.github]\n"
            f"app_id = {FORGE_APP_ID}\n"
            f'private_key_file = "{key}"\n'
            f'api_base = "{FORGE_API}"\n'
            "\n[[delivery.github.installations]]\n"
            f'owner = "{owner}"\n'
            f"installation_id = {FORGE_INSTALLATION}\n")


def credential_profiles():
    """aq-git's operator credential map with the GitHub App profile (docs/operations/delivery-enrollment.md)."""
    return json.dumps({APP_PROFILE: {"kind": "github_app", "token_dir": GRANTS}}, sort_keys=True) + "\n"


def overlay(image, forge_dir, script):
    """Compose overlay: the forge service, and its CA, grants and App key in aq-git and the server."""
    command = ("chown 10001:10001 /grants && chmod 0700 /grants && exec python3 /fixture/handoff_forge.py "
               f"--root /forge --cert /certs/server.pem --key /certs/server.key --api-base {FORGE_API} "
               f"--owner {FORGE_OWNER}")
    # Replace the server image's inherited aq-server healthcheck with a real control-plane read.
    probe = f"import urllib.request; urllib.request.urlopen('http://127.0.0.1:{FORGE_CONTROL_PORT}/', timeout=2).close()"
    return (
        "services:\n"
        "  forge:\n"
        f"    image: {image}\n"
        "    user: '0:0'\n"
        f"    entrypoint: [sh, -ec, {json.dumps(command)}]\n"
        "    healthcheck:\n"
        f"      test: [CMD, python3, -c, {json.dumps(probe)}]\n"
        "      interval: 2s\n      timeout: 3s\n      retries: 30\n"
        "    networks:\n"
        "      edge:\n"
        "        aliases: [github.com]\n"
        f"    ports: ['127.0.0.1::{FORGE_CONTROL_PORT}']\n"
        "    volumes:\n"
        f"      - {script}:/fixture/handoff_forge.py:ro\n"
        f"      - {forge_dir / 'certs'}:/certs:ro\n"
        "      - forge_grants:/grants\n"
        "  aq-git:\n"
        "    volumes:\n"
        f"      - {forge_dir / 'ca-bundle.crt'}:{CA_BUNDLE}:ro\n"
        f"      - forge_grants:{GRANTS}:ro\n"
        "  server:\n"
        "    volumes:\n"
        f"      - {forge_dir / 'app.pem'}:{APP_KEY}:ro\n"
        f"      - forge_grants:{GRANTS}\n"
        "volumes:\n"
        "  forge_grants: {}\n")


def delivery_catalogue(settlement):
    """The host catalogue and scope of a live server, so the shipped playbooks install and run."""
    old, inspection = 'profile = "human_review_v2"\n', "[[playbooks.deployments]]"
    if settlement.count(old) != 1 or settlement.count(inspection) != 1:
        raise hs.ScenarioError("the development playbook configuration changed shape")
    return settlement.split(inspection)[0].replace(old, 'profile = "host_v10"\ninstallation_routing = true\ndeployments = []\n')


def enable_checkout(node, runtime):
    """A delivery grant requires a Git checkout. Keep D1's bundle workers unchanged until X7d."""
    path = node.config_dir / "native.json"
    document = json.loads(path.read_text())
    state = node.home / "publication-state"
    root = state / "git"
    state.mkdir(mode=0o700, exist_ok=True)
    root.mkdir(mode=0o700, exist_ok=True)
    document.update(state_dir=str(state), git_root=str(root), node_git={
        "repositories": str(node.home / "repositories"), "git": str(runtime / "git-runtime/bin/git"),
        "author_name": "AQ Recovery Fixture", "author_email": "fixture@invalid",
        "command_timeout_ms": 60000, "push_attempts": 3, "retry_delay_ms": 100,
    })
    docker = document["executor"]["settings"]["host"]["docker_local"]
    docker["workspace_bind_paths"] = {"worker_root": str(node.home), "daemon_root": str(node.home)}
    path.write_text(json.dumps(document))


def prepare_files(forge_dir, system_bundle=Path(CA_BUNDLE)):
    """Certificates, the CA bundle central aq-git trusts and the GitHub App key, all generated for this run."""
    forge_dir = Path(forge_dir)
    certs = handoff_forge.make_certificates(forge_dir / "certs", hosts=("github.com", "forge", "localhost"))
    ca = certs["ca"].read_text()
    system = system_bundle.read_text() if system_bundle.is_file() else ""
    (forge_dir / "ca-bundle.crt").write_text(system + ("\n" if system and not system.endswith("\n") else "") + ca)
    subprocess.run(["openssl", "genrsa", "-out", str(forge_dir / "app.pem"), "2048"], check=True, capture_output=True)
    # The server (uid 10001) reads the disposable key through a read-only bind mount.
    for name in ("app.pem", "ca-bundle.crt"):
        (forge_dir / name).chmod(0o644)
    certs["key"].chmod(0o644)
    return certs


class Publication:
    """The fake forge and the projects registered against it, driven through `backend`'s commands."""

    def __init__(self, backend):
        self.b = backend
        self.dir = None
        self.control = None
        self.projects = {}
        self.events_seen = 0

    # Stack wiring ----------------------------------------------------------

    def vault(self, text):
        """`text` (the generated vault) with the forge's tables appended once."""
        sections = vault_sections()
        return text if sections in text else text + sections

    def prepare(self, work):
        self.dir = Path(work) / "forge"
        self.dir.mkdir(parents=True, exist_ok=True)
        prepare_files(self.dir)
        path = Path(work) / "compose.forge.yaml"
        path.write_text(overlay(self.b.prepared["AQ_SERVER_IMAGE"], self.dir, hs.ROOT / "scripts/handoff_forge.py"))
        return path

    def start(self):
        self.b.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "120", "forge", label="forge-up")
        port = self.b.compose("port", "forge", str(FORGE_CONTROL_PORT), label="forge-port").strip().rsplit(":", 1)[1]
        self.control = "http://127.0.0.1:" + port
        self.b.wait("the fake forge", lambda: self.state(), 60)
        # aq-git reads its credential map at startup; it is written as aq-git's own user, mode 0600.
        self.b.compose("exec", "-T", "aq-git", "sh", "-ec",
                       f"umask 077; cat > {AQ_GIT_PROFILES}.tmp; mv {AQ_GIT_PROFILES}.tmp {AQ_GIT_PROFILES}",
                       label="aq-git-credential-profiles", input=credential_profiles())
        self.b.compose("up", "-d", "--no-build", "--force-recreate", "--wait", "--wait-timeout", "300", "aq-git",
                       label="aq-git-with-forge")
        self.b.ids.setdefault("forge", {})["control"] = self.control

    def state(self):
        try:
            return self.b.http(self.control + "/")[1]
        except (hs.ScenarioError, OSError) as error:
            raise hs.ScenarioError(f"the fake forge does not answer: {error}") from error

    # Forge control -----------------------------------------------------------

    def mode(self, mode, once=False):
        found = self.b.http(self.control + "/mode", {"mode": mode, "once": once})[1]
        self.b.ids.setdefault("forge", {}).setdefault("modes", []).append({"at": hs.utc(), **found})
        return found

    def events(self):
        return self.b.http(self.control + "/events")[1]["events"]

    def refs(self, name):
        return self.b.http(f"{self.control}/repos/{FORGE_OWNER}/{name}/refs")[1]

    def pulls(self, name):
        return self.b.http(f"{self.control}/repos/{FORGE_OWNER}/{name}/pulls")[1]

    def file(self, name, rev, path):
        return self.b.http(f"{self.control}/repos/{FORGE_OWNER}/{name}/file?rev={rev}&path={path}")[1]["text"]

    def seed(self, name, files, message):
        return self.b.http(self.control + "/seed", {"owner": FORGE_OWNER, "name": name, "files": files,
                                                    "message": message})[1]["commit"]

    # Projects ----------------------------------------------------------------

    def enable_delivery(self):
        """Select the delivery profile before first boot. Namespace profiles are immutable."""
        b = self.b
        settlement = b.dev.settlement_config
        b.dev.settlement_config = lambda *args: delivery_catalogue(settlement(*args))
        b.dev.enable_settlement()
        # The dev helper recreates services without the forge volumes.
        b.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "120", "aq-git", label="forge-trust")

        def ready():
            installed = b.http(b.server + "/api/playbooks/status")[1]["playbook_reinstall"]
            if (installed or {}).get("status") != "ready":
                raise hs.ScenarioError(json.dumps(installed)[:800])
            return installed
        b.wait("the shipped delivery playbook", ready, 120)
        b.http(b.server + "/api/settings/routing", {"enabled": False})

    def register(self, name):
        """Register the forge repository `name` as a dashboard project and wait until it is bound."""
        if name in self.projects:
            return self.projects[name]
        b = self.b
        _, options = b.http(b.server + "/api/repositories/projects")
        if options.get("unavailable"):
            raise hs.ScenarioError(f"project registration is unavailable: {options['unavailable']}")
        # The environment the D1 seed project's binding allows: the fixture role already launches in it.
        seed = b.rows("SELECT binding -> 'allowed_environments' FROM project_execution_bindings "
                      "WHERE project_id = :'p0'", b.dev.PROJECT, label="seed-environments")
        listed = options.get("environments") or []
        environment = next((e for e in (seed[0] if seed and isinstance(seed[0], list) else []) if e in listed),
                           listed[0] if listed else None)
        role, level = b.default_role(), b.default_intelligence()
        for value, listed in ((role, "roles"), (level, "levels"), (environment, "environments")):
            if value not in (options.get(listed) or []):
                raise hs.ScenarioError(f"registration options list no {listed[:-1]} {value!r}: {options.get(listed)}")
        operation = str(uuid.uuid4())
        body = {"operation_id": operation, "mode": "existing", "name": "Two-worker publication " + name,
                "github": {"owner": FORGE_OWNER, "name": name}, "default_role": role, "default_intelligence": level,
                "environment": environment, "credential_profile": APP_PROFILE}

        def bound():
            status, receipt = b.http(b.server + "/api/repositories/projects", body, expected=None)
            if status in (200, 201) and isinstance(receipt, dict) and receipt.get("disposition") == "bound" \
                    and receipt.get("execution") is not False:
                return receipt
            raise hs.ScenarioError(f"registration answered {status}: {hs.sanitize(json.dumps(receipt))[:800]}")
        receipt = b.wait(f"the forge project {name} to be bound", bound, REGISTER_S)
        project = {"name": name, "operation_id": operation, "project_id": receipt["project_id"],
                   "repository_id": derived(operation, "repository"), "workspace": derived(operation, "workspace"),
                   "default_branch": receipt.get("default_branch")}
        if project["project_id"] != derived(operation, "project"):
            raise hs.ScenarioError("the registered project is not the one its operation derives")
        rows = b.rows("SELECT json_build_object('step', step, 'generation', state -> 'binding_generation', "
                      "'remote_url', state ->> 'remote_url') FROM repository_onboardings WHERE repository_id = :'p0'",
                      project["repository_id"], label="forge-onboarding")
        project["onboarding"] = rows[0] if rows else None
        # The playbook holds every result until the project's required checks are set; none are.
        key = REQUIRED_CHECKS.format(project=project["project_id"])
        b.http(b.server + "/api/v1/settings/value", {"key": key, "value": [], "expected_revision": "0",
                                                     "operation_id": str(uuid.uuid4())}, method="PUT")
        self.projects[name] = project
        b.ids.setdefault("forge", {}).setdefault("projects", []).append(hs.sanitize(project))
        return project

    def sync(self, project):
        """A fresh central fetch of the project's main, as the D1 project's refresh does."""
        generation = (project.get("onboarding") or {}).get("generation") or 1
        request = dict(protocol_version=1, request_id=str(uuid.uuid4()), operation="repo.sync",
                       params={"refs": [TARGET]}, deadline_ms=10000, repository_id=project["repository_id"],
                       expected_binding_generation=int(generation), operation_id=str(uuid.uuid4()))
        out = self.b.compose("exec", "-T", "aq-git", "aq-git", "--socket", "/run/aq-git/central.sock", "--input", "-",
                             "--json", "request", label="forge-sync", input=json.dumps(request) + "\n", check=False,
                             quiet=True)
        try:
            return json.loads(out).get("ok") is True
        except ValueError:
            return False

    # Recovery commands (owner routes of result.publication.*) ----------------

    def result(self, attempt):
        rows = self.b.rows("SELECT json_build_object('report_id', r.report_id, 'revision', p.report_digest) "
                           "FROM profiled_result_heads r JOIN profiled_result_reports p USING (attempt_id, report_id) "
                           "WHERE r.attempt_id = :'p0'", attempt["attempt_id"], label="forge-result")
        if not rows:
            raise hs.ScenarioError(f"attempt {attempt['attempt_id']} has no result yet")
        return rows[0]

    def route(self, project, attempt, suffix=""):
        found = self.result(attempt)
        return (f"{self.b.server}/api/projects/{project['project_id']}/results/{found['report_id']}"
                f"/revisions/{found['revision']}/publication{suffix}")

    def show(self, project, attempt):
        return self.b.http(self.route(project, attempt) + f"?repository_id={project['repository_id']}",
                           expected=None)

    def redispatch(self, project, attempt):
        return self.b.http(self.route(project, attempt, "/redispatch"),
                           {"repository_id": project["repository_id"], "operation_id": str(uuid.uuid4())},
                           expected=None)

    def reconcile(self, project, attempt, publication_operation_id, operation_id=None):
        return self.b.http(self.route(project, attempt, "/reconcile"),
                           {"repository_id": project["repository_id"], "operation_id": operation_id or str(uuid.uuid4()),
                            "publication_operation_id": publication_operation_id}, expected=None)


def publication_operations(shown):
    """Publication operation IDs that result.publication.show lists, oldest first."""
    found = []
    for entry in reversed((shown or {}).get("operations") or []):
        oid = entry.get("publication_operation_id") or entry.get("operation_id")
        if isinstance(oid, str) and re.fullmatch(r"[0-9a-f-]{36}", oid) and oid not in found:
            found.append(oid)
    return found


def landed_pushes(events, name, ref):
    """Forge push events of repository `name` after which `ref` existed: each one landed."""
    full = f"{FORGE_OWNER}/{name}"
    landed, previous = [], None
    for event in events:
        if event.get("event") != "push" or event.get("repository") != full:
            continue
        current = (event.get("refs") or {}).get(ref)
        if current and current != previous:
            landed.append({"at": event.get("at"), "mode": event.get("mode"), "head": current})
        previous = current
    return landed
