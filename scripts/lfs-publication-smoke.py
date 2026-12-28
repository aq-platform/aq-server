#!/usr/bin/env python3
"""LFS from protected main through real workers, publication, merge and return.

The L9e stack (two enrolled native workers, central aq-git, the shipped
delivery playbook) with a disposable GitHub, `lfs_forge.py`, as its only
upstream. Nothing here reaches github.com: inside the stack that name is the
forge, and its certificate authority is the only one central Git trusts.
"""
import base64
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid

import handoff_scenarios as hs
import handoff_stack as stack
import lfs_custody_fixture as asset
from lfs_forge import CHECK

custody = stack.load("lfs_custody_smoke", "lfs-custody-smoke.py")
OWNER, NAME = "fixture", "brand-assets"
URL = f"https://github.com/{OWNER}/{NAME}.git"
CA = "/etc/ssl/certs/ca-certificates.crt"
TOKEN_PATH = "/var/lib/aq/git/fixture-token"
KEY_PATH = "/var/lib/aq/credentials/fixture-github-app.pem"
SOURCES = ("lfs-publication-smoke.py", "lfs_forge.py", "lfs-custody-smoke.py", "lfs_custody_fixture.py",
           "handoff-fixture-agent.py")
# Official clients in a new container: the credential arrives on stdin and is
# sent only to the repository, never to the object store.
FRESH = r"""set -eu
read -r token
cd /tmp
export HOME=/tmp GIT_TERMINAL_PROMPT=0 GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/tmp/gitconfig
git config --file /tmp/gitconfig "http.$1.extraHeader" "Authorization: Basic $(printf 'x-access-token:%s' "$token" | base64 -w0)"
git lfs install --skip-repo >/dev/null
git clone --quiet --branch "$2" "$1" clone >&2
cd clone
exec python3 - "$3" "$4" <<'PY'
import hashlib, json, subprocess, sys
path, revisions = sys.argv[1], json.loads(sys.argv[2])
def git(*args): return subprocess.run(["git", *args], check=True, stdout=subprocess.PIPE).stdout
def facts(data): return {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}
found = {"head": git("rev-parse", "HEAD").decode().strip(), "git": git("--version").decode().strip(),
         "git_lfs": git("lfs", "version").decode().split()[0], "revisions": {}}
for name in ["HEAD", *revisions]:
    git("checkout", "--quiet", name)
    found["revisions"][name] = {"asset": facts(open(path, "rb").read()), "pointer": git("show", f"HEAD:{path}").decode()}
git("checkout", "--quiet", found["head"])
found["files"] = git("ls-tree", "-r", "--name-only", "HEAD").decode().splitlines()
found["build"] = open("build/brand.txt").read() if "build/brand.txt" in found["files"] else None
print(json.dumps(found))
PY
"""


# The project follows protected main, as a live project does, instead of one frozen commit.
FOLLOW_MAIN = custody.PROFILED_LFS.replace("print(", "make=profiled.profiled_config; follow=lambda c: (c['projects'][0].update(source={'kind':'named_ref',"
               "'reference':profiled.TARGET}), c)[1]; profiled.profiled_config=lambda *a: follow(make(*a)); print(")


# What delivery has done, for the error of a wait that timed out.
DELIVERY_STATE = {
    "decisions": "SELECT row_to_json(d) FROM delivery_decisions d",
    "operations": "SELECT json_build_array(command_name,status,output,request->>'answer_note',"
                  "request#>>'{lfs_publication_wait,cause}') FROM playbook_host_operations ORDER BY created_at_ms DESC LIMIT 8",
    "settlements": "SELECT json_build_array(disposition,reason) FROM profiled_auto_settlements",
    "evidence": "SELECT json_build_array(state,evidence->>'phase') FROM profiled_delivery_evidence",
    "outbox": "SELECT json_build_array(status,count(*)) FROM playbook_outbox GROUP BY status",
    "statements": "SELECT json_build_array(state,wait_event_type,wait_event,now()-xact_start,left(query,160)) "
                  "FROM pg_stat_activity WHERE xact_start<now()-interval '5 seconds'",
}


def delivery_catalogue(settlement):
    """The host catalogue and scope of a live server, so the shipped playbooks install and run."""
    old, inspection = 'profile = "human_review_v2"\n', "[[playbooks.deployments]]"
    if settlement.count(old) != 1 or settlement.count(inspection) != 1:
        raise hs.ScenarioError("the development playbook configuration changed shape")
    return settlement.split(inspection)[0].replace(old, 'profile = "host_v10"\ninstallation_routing = true\ndeployments = []\n')


def openssl(*args):
    subprocess.run(["openssl", *map(str, args)], check=True, capture_output=True)


# The admission decision of a task that has used its launches without one grant.
GAVE_UP = "never_granted_retry_bound_exhausted"


class ImageBackend(custody.ImageBackend):
    slots = 2
    profiled_code = FOLLOW_MAIN
    available = False
    conflict = None  # what the conflicting return's case continues from

    def identities(self):
        return {**super().identities(), "scenario": "lfs-publication/v1",
                "scenario_sources": {name: stack.sha_file(hs.ROOT / "scripts" / name) for name in SOURCES}}

    # Stack ---------------------------------------------------------------

    def start_stack(self):
        materials = self.work / "forge"
        materials.mkdir()
        self.token = "aq-fixture-" + secrets.token_hex(24)
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=github.com",
                "-addext", "subjectAltName=DNS:github.com", "-keyout", materials / "key.pem", "-out", materials / "ca.pem")
        openssl("genrsa", "-traditional", "-out", materials / "app.pem", "2048")
        (materials / "token").write_text(self.token + "\n")
        (materials / "ca.pem").chmod(0o644)
        override = self.work / "compose.lfs-forge.yaml"
        user = f"{os.getuid()}:{os.getgid()}"
        # Same service definition file for every later `compose up`.
        override.write_text(
            "services:\n  forge:\n"
            "    image: ${AQ_SERVER_IMAGE}\n"
            f"    user: '{user}'\n"
            "    entrypoint: [python3, /fixture/lfs_forge.py, --root, /forge, --git, /opt/aq-git-runtime/bin/git, "
            f"--repository, {OWNER}/{NAME}, --token-file, /materials/token, --certificate, /materials/ca.pem, "
            "--key, /materials/key.pem, --ports, '443,8080,8099']\n"
            "    ports: ['127.0.0.1::8099']\n"
            "    networks: {edge: {aliases: [github.com]}}\n"
            f"    tmpfs: ['/forge:uid={os.getuid()},gid={os.getgid()},mode=0700']\n"
            "    init: true\n    read_only: true\n    cap_drop: [ALL]\n    volumes:\n"
            f"      - {hs.ROOT / 'scripts/lfs_forge.py'}:/fixture/lfs_forge.py:ro\n"
            f"      - {materials}:/materials:ro\n"
            "  fresh-client:\n"
            "    image: ${AQ_SERVER_IMAGE}\n    profiles: [fresh]\n    user: '10001:10001'\n"
            "    entrypoint: [/bin/sh]\n    networks: [edge]\n    read_only: true\n    cap_drop: [ALL]\n"
            "    tmpfs: ['/tmp:mode=1777']\n"
            f"    volumes: ['{materials / 'ca.pem'}:{CA}:ro']\n"
            "  aq-git:\n"
            f"    volumes: ['{materials / 'ca.pem'}:{CA}:ro']\n")
        self.forge_override = override
        super().start_stack()

    @property
    def compose_overrides(self):
        return self._overrides

    @compose_overrides.setter
    def compose_overrides(self, value):
        # The parent replaces this list when it starts the stack.
        forge = getattr(self, "forge_override", None)
        self._overrides = [*value, *([forge] if forge else [])]

    def delivery_config(self):
        return (super().delivery_config() +
                "[delivery.github]\napp_id = 1\n"
                f'private_key_file = "{KEY_PATH}"\napi_base = "http://forge:8080"\n'
                f'installations = [{{ owner = "{OWNER}", installation_id = 1 }}]\n'
                '[onboarding]\ngithub_api_url = "http://forge:8080"\n')

    def forge(self, path="/", /, **body):
        return self.http(self.forge_control + path, body)[1]

    def events(self, kind):
        return [event for event in self.forge()["events"] if event["event"] == kind]

    def place(self, service, path, content, label):
        self.compose("exec", "-T", service, "sh", "-ec",
                     f"umask 077; mkdir -p {path.rsplit('/', 1)[0]}; cat > {path}", input=content, secret=True, label=label)

    def seed(self):
        self.compose("up", "-d", "--no-build", "forge", label="forge-up")
        port = self.compose("port", "forge", "8099", label="forge-port").strip().rsplit(":", 1)[1]
        self.forge_control = "http://127.0.0.1:" + port
        self.wait("the disposable forge", lambda: self.forge_ready(), 60)
        self.advance({"README.md": b"Disposable brand assets.\n", asset.PUBLICATION_MARKER: b"LFS publication fixture.\n",
                      "design/.gitattributes": asset.ATTRIBUTES.encode()}, "Track brand assets")
        self.place("aq-git", TOKEN_PATH, self.token + "\n", "forge-credential")
        self.place("aq-git", "/var/lib/aq/git/credential_profiles.json", json.dumps({"fixture": {
            "kind": "https_token", "remote_url": URL, "token_path": TOKEN_PATH}}), "forge-credential-profile")
        self.place("server", KEY_PATH, (self.work / "forge/app.pem").read_text(), "forge-app-key")
        self.dev.register_seed_repository = lambda state, choice, _local: self.dev.git_request(
            state, "repo.register", {"binding": {
                "identity": "lfs-publication", "mode": "central", "remote_url": choice["url"],
                "credential_profile": "fixture", "allowed_refs": ["refs/heads/main"],
                "allowed_targets": ["refs/heads/main"], "allowed_target_prefixes": ["refs/heads/aq/"]}},
            mutation=str(uuid.uuid4()))
        os.environ.update(DEV_SCRATCH_REPO_URL=URL, DEV_SCRATCH_BASE_BRANCH="main", DEV_SCRATCH_CREDENTIAL_REF="none")
        self.seeded = self.dev.seed()
        settlement = self.dev.settlement_config
        self.dev.settlement_config = lambda *args: delivery_catalogue(settlement(*args))
        self.dev.enable_settlement()
        # It recreated central Git from the plain stack files, without the forge's authority.
        self.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "120", "aq-git", label="forge-trust")
        self.retire(self.dev.TASK, "E0 placeholder task, not part of the publication test")
        self.git_rpc(self.dev.REPOSITORY, "repo.sync", {"refs": ["refs/heads/main"]}, mutate=True)
        self.http(self.server + "/api/repositories/adopt", {
            "operation_id": str(uuid.uuid4()), "project_id": self.dev.PROJECT, "repository_id": self.dev.REPOSITORY,
            "expected_binding_generation": 1, "github": {"owner": OWNER, "name": NAME}, "remote_url": URL,
            "default_branch": "main"})
        self.setting("delivery.required_checks", [CHECK])
        self.wait("the shipped playbooks", self.playbooks_ready, 120)
        # Choosing a route needs a judgment model; with routing off, tasks use the only profile.
        self.http(self.server + "/api/settings/routing", {"enabled": False})
        # The forge answers at once and has no rate limit: look at it more often than at GitHub.
        path = self.server + "/api/settings/delivery-limits"
        current = self.http(path)[1]
        self.http(path, {"limits": {**current["limits"], "github_poll_interval_ms": 5000, "main_sync_interval_ms": 10000},
                         "expected_revision": current["revision"], "operation_id": str(uuid.uuid4())}, method="PUT")

    def configure_execution(self):
        super().configure_execution()
        # After the definitions are generated: workers meet the asset only through main.
        self.advance({asset.PATH: asset.revision(1)}, "Brand asset revision 1")

    def playbooks_ready(self):
        installed = self.http(self.server + "/api/playbooks/status")[1]["playbook_reinstall"]
        if (installed or {}).get("status") != "ready":
            raise hs.ScenarioError(json.dumps(installed)[:900])
        return installed

    def forge_ready(self):
        try:
            return self.forge()
        except OSError as error:
            raise hs.ScenarioError("the forge is not ready") from error

    def setting(self, name, value):
        key = f"project.{self.dev.PROJECT}.{name}"
        _, found = self.http(f"{self.server}/api/v1/settings/value?key={key}", expected=(200, 404))
        revision = str(((found or {}).get("data") or found or {}).get("revision", "0"))
        self.http(f"{self.server}/api/v1/settings/value", {
            "key": key, "value": value, "expected_revision": revision, "operation_id": str(uuid.uuid4())}, method="PUT")

    def advance(self, files, message):
        """Another contributor's commit on protected main."""
        for path, content in files.items():
            state = self.forge("/main", path=path, content=base64.b64encode(content).decode(), message=message)
        return state["main"]

    def profiled(self, command):
        # The primary source is main's current commit: fetch it before every use.
        if command != "observe":
            return super().profiled(command)
        super().profiled("sync")
        # Production attests availability with the owner's switch. A posted observation goes stale
        # in 30 s, and each renewal refuses every launch it falls into (offered, not yet proposed).
        if not self.available:
            operation = str(uuid.uuid4())
            self.http(f"{self.server}/api/v1/actions", {
                "operation_id": operation, "kind": "swarm.availability.set", "expected_versions": {},
                "subject": {"type": "swarm", "id": "owner-availability"},
                "payload": {"operation_id": operation, "available": True, "expected_generation": "1"}},
                expected=(200, 201, 202))
            self.available = self.rows("SELECT to_json(available) FROM owner_availability",
                                       label="publication-available") == [True]
        return None

    # Attempts --------------------------------------------------------------

    def worker(self, name):
        worker = super().worker(name)
        node = self.nodes[name]
        worker["node_ids"] = [tomllib.loads((node.config_dir / f"slots/{slot}/worker.toml").read_text())["node_id"]
                              for slot in range(1, self.slots + 1)]
        return worker

    def running(self, task, worker, after=()):
        def found():
            rows = self.rows("SELECT json_build_object('attempt_id', a.attempt_id, 'node', a.node_id, 'task', a.task_id, "
                             "'slot', s.slot, 'base', coalesce(g.lease,g.base), 'task_ref', g.task_ref) FROM execution_attempts a "
                             "JOIN execution_attempt_slots s USING(attempt_id) "
                             "JOIN delivery_git_grants g USING(attempt_id) JOIN profiled_phase_execution_grants p "
                             "USING(attempt_id) WHERE a.task_id=:'p0' ORDER BY a.attempt_id", task, label="publication-running")
            rows = [row for row in rows if row["attempt_id"] not in after and row["node"] in worker["node_ids"]]
            if rows:
                return rows[-1]
            admission = json.dumps(self.admission(task))[:1500]
            if GAVE_UP in admission:
                # Not a ScenarioError, which `wait` retries: AQ makes no further attempt.
                raise AssertionError(f"AQ stopped launching task {task}: {admission}")
            raise hs.ScenarioError(f"refusals: {json.dumps(self.refusals(task))}; admission: {admission}")
        return self.wait(f"task {task} on {worker['name']}", found, stack.RUNNING_S)

    def refusals(self, task):
        return self.rows("SELECT refusal FROM task_offer_refusals WHERE task_id=:'p0'", task, label="publication-refusals")

    def attempt_count(self, task):
        return self.rows("SELECT to_json(count(*)) FROM execution_attempts a JOIN profiled_phase_execution_grants p "
                         "USING(attempt_id) WHERE a.task_id=:'p0'", task, label="publication-attempts")[0]

    def sandbox(self, attempt):
        docker = ["docker", "--host", "unix://" + self.socket]
        found = self.run([*docker, "ps", "-q", "--filter", "label=aq.attempt=" + attempt["attempt_id"]],
                         label="publication-sandbox", quiet=True).split()
        return [*docker, "exec", "-i", found[0]] if len(found) == 1 else None

    def observed(self, attempt, number):
        def seen():
            sandbox = self.sandbox(attempt)
            raw = self.run([*sandbox, "cat", stack.OBSERVATION], label="publication-observation", check=False,
                           quiet=True) if sandbox else ""
            value = json.loads(raw) if raw.strip().startswith("{") else None
            if value and value.get("step", -1) >= number:
                return value
            raise hs.ScenarioError(f"agent report so far: {json.dumps(value)}")
        return self.wait(f"step {number} of attempt {attempt['attempt_id']}", seen, stack.RUNNING_S)

    def step(self, attempt, **todo):
        attempt["step"] = number = attempt.get("step", 0) + 1
        sandbox = self.sandbox(attempt)
        if not sandbox:
            raise hs.ScenarioError("the attempt has no running sandbox")
        self.run([*sandbox, "sh", "-ec", f"cat > {asset.STEP}.new; mv {asset.STEP}.new {asset.STEP}"],
                 input=json.dumps({"step": number, **todo}), label="publication-step")
        # The worker may remove the sandbox as soon as the agent has concluded.
        return None if "conclude" in todo else self.observed(attempt, number)

    def object_reads(self):
        """Worker downloads of LFS objects from the server, as the worker HTTP proxy saw them."""
        return [request for request in self.http(self.worker_control)[1]["requests"]
                if request["method"] == "GET" and request["path"].endswith("/object")
                and self.dev.REPOSITORY in request["path"]]

    # Delivery ----------------------------------------------------------------

    def pull(self, task):
        found = [pull for pull in self.forge()["pulls"] if pull["head"]["ref"] == f"aq/{task}"]
        if len(found) > 1:
            raise hs.ScenarioError("the task has more than one pull request")
        return found[0] if found else None

    def decisions(self, task):
        return self.rows("SELECT json_build_object('decision',decision,'reason',reason,'result',result_id) "
                         "FROM delivery_decisions WHERE task_id=:'p0' ORDER BY decided_at_ms", task,
                         label="publication-decisions")

    def pushed(self, attempt):
        rows = self.rows("SELECT to_json(head) FROM delivery_pushed_results WHERE attempt_id=:'p0' AND head IS NOT NULL",
                         attempt["attempt_id"], label="publication-pushed")
        return rows[0] if rows else None

    def until(self, description, check):
        """Wait for delivery, naming the decisions and forge events it has reached on a timeout."""
        def ready():
            value = check()
            if value:
                return value
            raise hs.ScenarioError(json.dumps({
                "events": [e["event"] for e in self.forge()["events"] if e["event"] != "git_credential_refused"][-12:],
                **{name: self.rows(query, label="publication-" + name) for name, query in DELIVERY_STATE.items()}})[:5000])
        return self.wait(description, ready, stack.SETTLE_S)

    def fresh(self, branch, revisions=()):
        """A new clone by the official clients, in a container that has never seen the objects."""
        raw = self.compose("run", "--rm", "--no-deps", "-T", "fresh-client", "-c", FRESH, "fresh", URL, branch, asset.PATH,
                           json.dumps(list(revisions)), input=self.token + "\n", label="fresh-client")
        return json.loads(raw.strip().splitlines()[-1])

    def merged(self, ctx, task, head, description):
        """Pass the required check on `head`; the playbook merges and completes the task once."""
        self.forge("/check", sha=head, conclusion="success")
        self.until(description, lambda: [d for d in self.decisions(task) if d["decision"] == "completed"])
        merges = [event for event in self.events("pull_request_merged") if event["head"] == head]
        ctx.equal(len(merges), 1, "one protected merge of the exact checked head")
        ctx.equal(len([d for d in self.decisions(task) if d["decision"] == "completed"]), 1, "one settlement")
        return merges[0]

    def block_upstream(self):
        raise hs.ScenarioError("the publication scenario controls its upstream through forge faults")


def expected(number):
    data = asset.revision(number)
    return {"asset": asset.facts(data), "pointer": asset.pointer(data).decode()}


def build_text(number):
    seen = asset.facts(asset.revision(number))
    return f"{seen['sha256']} {seen['size']}\n"


def conclusion(changes):
    return f"Outcome: done\nChanges: {changes}\nThe LFS publication fixture finished its steps."


def publication(ctx):
    b = ctx.backend
    first = b.worker("worker-one")
    ctx.defer("stop worker-one", lambda: b.quiesce(first))
    ctx.measure("clients", b.fresh("main") | {"files": None})
    downloads = len(b.events("lfs_download"))

    # Source objects missing or corrupt upstream: nothing starts, nothing is lost.
    b.forge("/mode", mode="missing")
    author = b.task(None, title="Publish the brand asset")
    ctx.defer("retire the author task", lambda: b.retire_task(author))
    b.start(first)
    for fault in ("missing", "corrupt"):
        b.forge("/mode", mode=fault)
        seen = len(b.events("lfs_batch"))
        b.wait(f"central Git to meet the {fault} object", lambda: len(b.events("lfs_batch")) > seen, stack.RUNNING_S)
        ctx.equal(b.attempt_count(author), 0, f"no sandbox starts while the source object is {fault}")
        ctx.event("source_fault_held", fault=fault, refusals=b.refusals(author))
    b.forge("/mode", mode="available")
    attempt = b.running(author, first)
    ready = b.observed(attempt, 0)
    ctx.equal(ready["asset"], asset.facts(asset.revision(1)), "the sandbox holds the asset's exact bytes")
    clean = [e for e in b.events("lfs_download")[downloads:] if not e["corrupt"]]
    ctx.equal(len(clean), 1, "central Git downloaded the shared object once")
    ctx.equal(len(b.object_reads()), 1, "one first transfer to the worker")
    # Fresh clients download too, from their own addresses.
    central = lambda: len([e for e in b.events("lfs_download") if e["client"] == clean[0]["client"]])
    ctx.event("first_transfer", attempt=attempt["attempt_id"])

    # Build, code-only checkpoint, asset edit and its revert.
    code = b.step(attempt, build=True, files={"src/consumer.txt": "uses the brand asset\n"}, message="Use the brand asset")
    ctx.equal(code["asset"], asset.facts(asset.revision(1)), "a code-only checkpoint leaves the asset alone")
    b.step(attempt, revision=2, message="Asset revision 2")
    reverted = b.step(attempt, revision=1, message="Revert asset revision 2")
    ctx.equal(reverted["asset"], asset.facts(asset.revision(1)), "the tip holds revision 1 again")
    commits = reverted["commits"]
    ctx.equal(len(set(commits)), 3, "code, edit and revert are separate commits")

    # Publication: each fault keeps the finished work and the destination ref.
    main = b.forge()["main"]
    b.forge("/mode", mode="upload-denied")
    b.step(attempt, conclude=conclusion("src/consumer.txt, build/brand.txt"))
    # The next two tasks start on the warm worker meanwhile.
    transfers = lambda: (len(b.object_reads()), central())
    before = transfers()
    warm = [b.task(None, title=title) for title in ("Change code only", "Change the asset")]
    for task in warm:
        ctx.defer("retire " + task, lambda task=task: (b.conflict or {}).get("task") == task or b.retire_task(task))
    for fault, event in (("upload-denied", "lfs_upload_denied"), ("upload-interrupt", "lfs_upload_interrupted")):
        b.forge("/mode", mode=fault)
        seen = len(b.events(event))
        b.until(f"publication to meet {fault}", lambda: len(b.events(event)) > seen)
        ctx.equal(b.events("branch_pushed"), [], f"{fault}: no remote branch without its objects")
        ctx.equal(b.forge()["main"], main, f"{fault}: main unchanged")
        ctx.check(b.pushed(attempt), f"{fault}: the finished work stays in central custody")
        ctx.event("publication_fault_held", fault=fault)
    b.forge("/mode", mode="push-reply-lost")
    pull = b.until("the pull request", lambda: b.pull(author))
    head = pull["head"]["sha"]
    ctx.equal(len(b.events("push_reply_lost")), 1, "the first successful push lost its answer")
    ctx.equal([e["head"] for e in b.events("branch_pushed")], [head], "one push of one head despite the lost answer")
    ctx.equal(head, b.pushed(attempt), "the published head is the worker's result")
    ctx.equal(b.attempt_count(author), 1, "no replacement attempt")
    published = b.fresh(f"aq/{author}", commits)
    ctx.equal([published["revisions"][c] for c in commits], [expected(1), expected(2), expected(1)],
              "official clients download every revision, the reverted one included")
    ctx.equal(published["build"], build_text(1), "the build used the asset's bytes")
    ctx.event("pull_request_head_verified", head=head)

    # Main moves independently before the merge.
    moved = b.advance({"docs/guide.md": b"independent change\n"}, "Independent guide")
    merge = b.merged(ctx, author, head, "the author task to merge")
    ctx.equal(merge["base"], moved, "the merged candidate includes the independent change")
    after = b.fresh("main", commits)
    ctx.equal(after["revisions"]["HEAD"], expected(1), "a fresh clone of main has the asset's bytes")
    ctx.check({"docs/guide.md", "src/consumer.txt"} <= set(after["files"]), "both changes are on main")
    ctx.event("protected_publication", merge=merge["merge"])

    second = concurrent_and_returned(ctx, first, warm, lambda: ctx.equal(transfers(), before, "warm attempts transfer nothing from the server or upstream"))
    for name, worker in (("worker-one", first), ("worker-two", second)):
        used = {"peak_memory_bytes": b.peak_memory(worker),
                "store_bytes": b.store_bytes(worker) + hs.directory_bytes(worker["repositories"])}
        ctx.check(all(used.values()), f"{name}: peak memory and storage were measured")
        ctx.measure(name, used)
    ctx.measure("upstream_objects", b.forge()["assets"])


def slot_identity(attempt):
    # Each enrolled node numbers its own slots, even on the same worker service.
    return attempt["node"], attempt["slot"]


def concurrent_and_returned(ctx, first, tasks, no_transfer):
    """Two warm attempts at once; then both return, one of them with an asset conflict."""
    b = ctx.backend
    code, edit = tasks
    coder, editor = b.running(code, first), b.running(edit, first)
    for attempt in (coder, editor):
        ctx.equal(b.observed(attempt, 0)["asset"], asset.facts(asset.revision(1)), "warm attempt holds exact bytes")
    ctx.check(slot_identity(coder) != slot_identity(editor) and b.sandbox(coder) and b.sandbox(editor),
              "the two attempts run at once in separate slots")
    no_transfer()
    reads = len(b.object_reads())
    b.step(editor, revision=3, message="Asset revision 3")
    changed = b.step(coder, build=True, files={"src/second.txt": "second consumer\n"}, message="Second consumer")
    ctx.equal(changed["asset"], asset.facts(asset.revision(1)), "one attempt's edit leaves the other's asset intact")
    b.step(editor, conclude=conclusion(asset.PATH))
    b.step(coder, conclude=conclusion("src/second.txt"))
    coded, edited = (b.until("both pull requests", lambda task=task: b.pull(task)) for task in (code, edit))
    ctx.equal(b.fresh(f"aq/{edit}")["revisions"]["HEAD"], expected(3), "the edited asset is published intact")
    ctx.event("warm_attempts_published", transfers=len(b.object_reads()) - reads)

    # A cold worker takes both returns after main changed the asset.
    b.quiesce(first)
    main = b.advance({asset.PATH: asset.revision(4)}, "Brand asset revision 4")
    second = b.worker("worker-two")
    ctx.defer("stop worker-two", lambda: b.conflict or b.quiesce(second))
    ctx.equal(hs.directory_bytes(second["repositories"]), 0, "the second worker starts cold")
    b.forge("/check", sha=coded["head"]["sha"], conclusion="failure")
    b.forge("/check", sha=edited["head"]["sha"], conclusion="success")
    for task in (code, edit):
        b.until("delivery to send the result back", lambda task=task: [
            d for d in b.decisions(task) if d["decision"] == "returned"])
    ctx.equal(b.forge()["main"], main, "neither return changed main")
    started = time.monotonic()
    b.start(second)
    again = b.running(code, second, after=[coder["attempt_id"]])
    ctx.equal(b.observed(again, 0)["asset"], asset.facts(asset.revision(4)), "the return builds main's new asset bytes")
    ctx.measure("cold_worker_start_to_restored_sandbox_ms", round((time.monotonic() - started) * 1000))
    b.step(again, build=True, message="Rebuild with the current asset")
    b.step(again, conclude=conclusion(asset.BUILD))
    rebuilt = b.until("the returned head on the same pull request",
                      lambda: b.pushed(again) and b.pull(code)["head"]["sha"] == b.pushed(again) and b.pull(code))
    b.merged(ctx, code, rebuilt["head"]["sha"], "the returned task to merge")
    fresh = b.fresh("main")
    ctx.equal((fresh["revisions"]["HEAD"], fresh["build"]), (expected(4), build_text(4)),
              "main holds the new asset and the build made from it")
    ctx.event("nonconflicting_return_merged", head=rebuilt["head"]["sha"])

    # The next case takes the other return, its task and this worker over.
    b.conflict = {"task": edit, "worker": second, "attempt": editor["attempt_id"], "head": edited["head"]["sha"],
                  "main": main}
    return second


def conflicting_return(ctx):
    """Both sides changed the asset: both stay retrievable, and nothing merges before a resolution."""
    b = ctx.backend
    ctx.check(b.conflict, "the publication case reached its conflicting return")
    edit, second, main, returned = (b.conflict[key] for key in ("task", "worker", "main", "head"))
    ctx.defer("retire " + edit, lambda: b.retire_task(edit))
    ctx.defer("stop worker-two", lambda: b.quiesce(second))

    def unpublished():
        current = b.pull(edit)
        ctx.equal((current["state"], current["merged"], current["mergeable_state"]), ("open", False, "dirty"),
                  "the conflicting asset is not published")
        ctx.equal(b.fresh(f"aq/{edit}")["revisions"]["HEAD"], expected(3), "the task's asset is retained")
        ctx.equal(b.fresh("main")["revisions"]["HEAD"], expected(4), "main's asset is retained")

    unpublished()
    ctx.event("conflict_kept_both_assets", head=returned, main=main)
    # A lease-only plan cannot authorize the new asset. Require a specific
    # pre-offer refusal instead of treating a timeout or exhausted launches
    # as evidence of protection. Main may have advanced through the code PR.
    current_main = b.forge()["main"]
    def protected():
        return [row for row in b.refusals(edit)
                if row.get("code") == "workspace_source_unavailable"
                and "Returned LFS assets diverged" in row.get("detail", "")
                and returned in row["detail"]
                and any(oid in row["detail"] for oid in (main, current_main))]
    refusal = b.until("an actionable LFS conflict before any replacement launch", protected)
    ctx.equal(b.attempt_count(edit), 1, "the conflicting return consumes no new execution grant")
    unpublished()
    ctx.equal(b.pull(edit)["head"]["sha"], returned, "the conflicting task head has not moved")
    ctx.equal(b.forge()["main"], current_main, "the conflict did not move main")
    ctx.event("conflicting_return_held", refusal=refusal)


FIXTURES = (*custody.smoke.IMAGE_FIXTURE_NAMES, "git")
# In this order: the second case continues from the first.
CASES = [hs.Case("protected-lfs-publication", publication, fixtures=FIXTURES),
         hs.Case("conflicting-lfs-return", conflicting_return, fixtures=FIXTURES)]


def main(argv=None):
    argv = sys.argv if argv is None else argv
    evidence = os.environ.get("AQ_HANDOFF_EVIDENCE_DIR") or tempfile.mkdtemp(prefix="aq-lfs-publication-evidence-")
    return custody.smoke.main(
        [*argv, "--evidence-dir", evidence], backend=ImageBackend(evidence_dir=evidence), cases=CASES, evidence_argv=argv,
        fixtures={**custody.smoke.common_fixtures(), **custody.smoke.image_fixtures(os.environ)})


if __name__ == "__main__":
    sys.exit(main())
