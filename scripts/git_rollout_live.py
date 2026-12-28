"""Run the X9 cases against the disposable two-worker image stack."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import tomllib
import uuid

import handoff_scenarios as hs
import handoff_stack as stack
import lfs_custody_fixture as asset

lfs = stack.load("rollout_lfs_custody", "lfs-custody-smoke.py")
PROBE = "notes/rollout-probe.json"
UPDATER_CASES = {"upgrade-backup-restore", "cold-restore"}
CUSTODY_CASES = UPDATER_CASES | {"final-backup-expiry"}
BACKUPS = "/api/source-retention/lfs-backups"


def updater_playbooks(directory):
    # The engine and AQ share a database. Preserve separate roles and the
    # default dev stack by overriding only the disposable updater mounts.
    scripts = hs.ROOT / "scripts"
    init = (scripts / "dev-playbook-db.sh").read_text()
    init = init.replace("-d agent_q", "-d aq_server").replace(
        "GRANT CREATE ON DATABASE agent_q", "GRANT CONNECT, CREATE ON DATABASE aq_server")
    volumes = (scripts / "dev-init-volumes.sh").read_text().replace("dbname=agent_q ", "dbname=aq_server ")
    (directory / "updater-engine.sh").write_text(init)
    (directory / "updater-volumes.sh").write_text(volumes)


class Backend(lfs.ImageBackend):
    profiled_code = lfs.profiled_with_capabilities("lfs_v1", "submodule_v1")

    def __init__(self, case, **kwargs):
        super().__init__(**kwargs)
        self.case = case
        if case in UPDATER_CASES:
            self.login_database = "aq_server"
            self.login_secret = "server_database_password"
        self.database = self.login_database

    def start_stack(self):
        if self.case in UPDATER_CASES:
            self.updater_stack()
        super().start_stack()

    def updater_stack(self):
        # Use the production updater's database role, service and spool alongside
        # the development stack's auth, graph, Git and disposable vault.
        prepare = self.dev.prepare
        self.updater_state = self.base / "updater"
        self.updater_spool = self.updater_state / "spool"

        def configured():
            values = prepare()
            secret = Path(values["AQ_SECRETS_DIR"]) / "server_database_password"
            if not secret.exists():
                secret.write_bytes((secret.parent / "postgres_password").read_bytes())
                secret.chmod(0o644)
            vault = Path(values["AQ_VAULT_DIR"])
            path = vault / "config.toml"
            previous = path.read_text()
            updated = previous + '\n[updates]\nspool_dir = "/updater"\n'
            settlement = vault / "playbooks.toml"
            if settlement.exists():
                retained = settlement.read_text()
                if not retained.startswith(previous):
                    raise hs.ScenarioError("settlement vault lost its generated prefix")
                settlement.write_text(updated + retained[len(previous):])
            path.write_text(updated)
            return values

        self.dev.prepare = configured
        for name in ("requests", "status"):
            path = self.updater_spool / name
            path.mkdir(parents=True, mode=0o755)
        # Parent directories are host-only. Only these non-secret spool
        # directories are mounted in the fixture container.
        updater_playbooks(self.work)
        self.updater_overlay = self.work / "compose.updater.yaml"
        self.updater_overlay.write_text(f"""
services:
  postgres:
    environment:
      POSTGRES_INITDB_ARGS: --auth-local=trust
  server-db-init:
    profiles: !reset []
  playbook-db-init:
    depends_on:
      server-db-init: {{condition: service_completed_successfully}}
    volumes:
      - {self.work}/updater-engine.sh:/dev-playbook-db.sh:ro
  dev-state-init:
    volumes:
      - {self.work}/updater-volumes.sh:/dev-init-volumes.sh:ro
  server:
    depends_on:
      server-db-init: {{condition: service_completed_successfully}}
    secrets: [server_database_password]
    volumes:
      - {self.updater_spool}/requests:/updater/requests
      - {self.updater_spool}/status:/updater/status:ro
    command:
      - 'export PGPASSWORD="$$(cat /run/secrets/server_database_password)" DATABASE_URL="postgres://aq_server@postgres:5432/aq_server"; vault=/vault; if test -f /vault/settlement/config.toml; then vault=/vault/settlement; fi; exec aq-server serve --vault "$$vault"'
""")
        self.compose_overrides.append(self.updater_overlay)

        def dev_compose(env, *args, capture=True, input=None, timeout=None):
            return self.compose(*args, label="dev-" + args[0], env=env, input=input, timeout=timeout)

        self.dev.compose = dev_compose

    def query(self, query, *params, label="sql"):
        if self.database == "agent_q":
            return super().query(query, *params, label=label)
        args = [arg for i, value in enumerate(params) for arg in ("-v", f"p{i}={value}")]
        return self.compose("exec", "-T", "postgres", "psql", "-XqtA", "-U", "agent_q",
                            "-d", self.database, "-v", "ON_ERROR_STOP=1", *args,
                            input=query + "\n", label=label, quiet=True).strip()

    def reachable(self, url):
        try:
            return self.http(url, expected=None)[0] == 200
        except OSError:
            return False

    def seed(self):
        super().seed()
        if self.case not in CUSTODY_CASES:
            self.seed_base = self.upstream_base({**hs.PLAIN_BASE, PROBE: "[]\n"}, "Ordinary rollout probe")

    def task(self, repo, title, *, lfs_source=None):
        if lfs_source is None:
            lfs_source = self.case in CUSTODY_CASES
        if lfs_source:
            return super().task(repo, title)
        task = stack.ImageBackend.task(self, repo, title)
        _, node = self.http(self.graph_url("/nodes/" + task), token=self.graph_token())
        node = node.get("node", node)
        self.mutate("rollout-project-" + task, "scope the rollout probe", [{
            "op": "update_node", "id": task, "expected_version": node["version"],
            "patch": {"metadata": {**node.get("metadata", {}), "aq:project_id": self.dev.PROJECT}}}])
        return task

    def runtime_profile(self, worker, *, lfs_enabled):
        node = self.nodes[worker["name"]]
        path = node.config_dir / "native.json"
        native = json.loads(path.read_text())
        git = self.base / "runtime/git-runtime/bin/git"
        if lfs_enabled:
            native["node_git"]["git"] = str(git)
        else:
            # A disposable older feature profile. The real worker still runs
            # and probes the rest of Git and its environment normally.
            # Preparation uses configured capabilities while registration
            # reports probes. An older profile must not claim LFS at either step.
            native["capabilities"] = [c for c in native["capabilities"] if c["id"] != "lfs_v1"]
            wrapper = node.home / "git-without-lfs"
            wrapper.write_text("#!/bin/sh\nfor arg do [ \"$arg\" != lfs ] || exit 1; done\nexec "
                               + stack.shell_quote(str(git)) + ' "$@"\n')
            wrapper.chmod(0o700)
            native["node_git"]["git"] = str(wrapper)
        path.write_text(json.dumps(native))

    def features(self, worker, *, lfs_enabled):
        def registered():
            found = self.rows("SELECT coalesce(state#>'{native,request,capabilities}', '[]') "
                              "FROM execution_nodes WHERE node_id=:'p0'",
                              worker["node_id"], label="worker-git-features")
            if not found:
                return None
            features = {row["id"] for row in found[0]}
            if "submodule_v1" in features and ("lfs_v1" in features) == lfs_enabled:
                return sorted(features)
            raise hs.ScenarioError(f"registered capabilities: {sorted(features)}")
        return self.wait("worker registered with its rollout capabilities", registered, 90)

    def refusal(self, task, reason):
        def refused():
            rows = self.rows("SELECT refusal FROM task_offer_refusals WHERE task_id=:'p0'",
                             task, label="rollout-refusal")
            if rows and reason in json.dumps(rows[0]):
                return rows[0]
            raise hs.ScenarioError(f"observed refusal: {rows}")
        return self.wait(f"{reason} hold for {task}", refused, 90)

    def finish_probe(self, attempt):
        sandbox = ["docker", "--host", "unix://" + self.socket]
        container, = self.run([*sandbox, "ps", "-q"], label="rollout-probe-sandbox").split()
        self.run([*sandbox, "exec", container, "touch", "/tmp/aq-rollout-finish"], label="conclude-rollout-probe")
        self.finish(attempt, published=False)
        pushed = self.wait("verified checkpoint on central task ref", lambda: self.rows(
            "SELECT to_json(p.head) FROM delivery_pushed_results p "
            "JOIN profiled_result_heads h USING (attempt_id, report_id) "
            "WHERE p.attempt_id=:'p0' AND p.head IS NOT NULL",
            attempt["attempt_id"], label="rollout-pushed-result"), 90)
        self.wait("probe sandbox stopped",
                  lambda: container not in self.run([*sandbox, "ps", "-q"], label="probe-sandbox-gone",
                                                    quiet=True).split(), 90)
        return pushed[0]

    def restart_server(self, *, recreate=False):
        args = ("up", "-d", "--no-build", "--force-recreate", "--wait", "--wait-timeout", "90", "server")
        if recreate:
            self.compose("run", "--rm", "--no-deps", "-T", "dev-state-init", label="rollout-sync-vault")
        self.compose(*(args if recreate else ("restart", "server")), label="rollout-server-restart")
        self.wait("server after restart", lambda: self.reachable(self.server + "/healthz"), 90)
        self.last_sync = 0

    def bind_child(self, repository, project, title):
        _, current = self.http(self.server + "/api/projects/" + self.dev.PROJECT)
        binding = current["binding"]
        binding.update(project_id=project, repository_id=repository, name=title)
        binding["ceilings"]["permissions"].append({"operation": "workspace.share.read",
                                                   "scope_reference": "project:" + self.dev.PROJECT})
        self.http(self.server + "/api/projects/" + project, {
            "operation_id": str(uuid.uuid4()), "expected_revision": 0, "binding": binding})

        # Child policies supply exact retention handles, but only the parent
        # may schedule this Graph workspace. Otherwise every enabled child
        # competes to project the parent task with the wrong read scope.
        self.http(self.server + "/api/projects/" + project + "/pause", {
            "operation_id": str(uuid.uuid4()), "reason": "Read-only source for the disposable parent drill"})

    def children(self, count):
        children = []
        for i in range(count):
            remote = f"/var/lib/aq/remotes/child-{i}.git"
            text = f"child {i}: pinned revision A\n"
            script = stack.base_script({"pin.txt": text}, "Child revision A", create=True)
            head = self.compose("exec", "-T", "aq-git", "sh", "-s", input=script.replace(stack.UPSTREAM, remote),
                                label="seed-child-A").strip()
            repository, project = str(uuid.uuid4()), str(uuid.uuid4())
            self.git_rpc(repository, "repo.register", {"binding": {
                "identity": "rollout-" + repository, "mode": "central", "remote_url": remote,
                "allow_file_transport": True, "allowed_refs": ["refs/heads/main"],
                "feature_profile": "no_attributes_v1"}}, mutate=True)
            pinned, handle = self.retain_main(repository)
            if pinned != head:
                raise hs.ScenarioError("retained child differs from the parent pin")
            # historical() resolves custody from a server sync or the child's
            # policy. A central Git checkpoint alone is invisible to the server.
            policy = self.base / "intelligence.toml"
            policy.write_text(lfs.secondary_policy(policy.read_text(), {
                "project_id": project, "enabled": True, "priority": 0,
                "source": {"kind": "immutable", "object": {"format": "sha1", "hex": pinned}},
                "retention_handle": handle}))
            later = stack.base_script({"pin.txt": f"child {i}: current revision B\n"}, "Child revision B")
            self.compose("exec", "-T", "aq-git", "sh", "-s", input=later.replace(stack.UPSTREAM, remote),
                         label="advance-child-B")
            self.git_rpc(repository, "repo.sync", {"refs": ["refs/heads/main"]}, mutate=True)
            self.bind_child(repository, project, f"Rollout child {i}")
            children.append(dict(name=f"child-{i}", project=project, repository=repository, remote=remote,
                                 head=head, file="pin.txt", digest=hs.sha256(text.encode())))
        return children

    def retain_main(self, repository, *, content=None):
        synced = self.git_rpc(repository, "repo.sync", {"refs": ["refs/heads/main"]}, mutate=True)
        oid = {"algorithm": "sha1", "hex": synced["refs"]["refs/heads/main"]}
        workspace = self.git_rpc(repository, "workspace.create", {"base": oid}, mutate=True)
        if content is not None:
            self.cache_fixture_asset(workspace, content)
        params = {"workspace_id": workspace["workspace_id"], "expected_generation": 1,
                  "expected_head": oid, "quiescent": True}
        saved = self.git_rpc(repository, "workspace.checkpoint", {**params, "mode": "head"}, mutate=True)
        self.git_rpc(repository, "workspace.retire",
                     {**params, "expected_generation": saved["workspace_generation"]}, mutate=True)
        return oid["hex"], saved["retention_handle"]

    def parent_with_children(self, children, *, custody=False, primary_lfs=False):
        modules = ""
        index = []
        files = {}
        for child in children:
            name, remote, head = (child[k] for k in ("name", "remote", "head"))
            path = f"deps/{name}"
            child["path"] = path
            modules += f'[submodule "{name}"]\n\tpath = {path}\n\turl = {remote}\n'
            index.append(f"git update-index --add --cacheinfo 160000,{head},{path}")
            files[f"{path}/{child['file']}"] = child["digest"]
        content = None
        if custody:
            base = {**lfs.BASE_FILES, "notes/rollout-pins.json": json.dumps(sorted(files))}
        else:
            base = dict(hs.PLAIN_BASE)
            if primary_lfs:
                content = b"mixed parent LFS asset\n"
                base.update({"design/.gitattributes": asset.ATTRIBUTES, asset.PATH: asset.pointer(content).decode()})
                files[asset.PATH] = asset.facts(content)["sha256"]
            base[PROBE] = json.dumps(sorted(files))
        script = stack.base_script({**base, ".gitmodules": modules}, "Rollout parent")
        script = script.replace("git add -A\n", "git add -A\n" + "\n".join(index) + "\n")
        self.compose("exec", "-T", "aq-git", "sh", "-s", input=script, label="seed-parent-links")
        head, handle = self.retain_main(self.dev.REPOSITORY, content=content)
        path = self.base / "intelligence.toml"
        current = path.read_text()
        config = tomllib.loads(current)["profiled_execution"]
        previous = config["projects"]
        updated = [{**p, "source": {"kind": "immutable", "object": {"format": "sha1", "hex": head}},
                    "retention_handle": handle} if p["project_id"] == self.dev.PROJECT else p for p in previous]
        profiled = stack.load("rollout_profiled", "profiled.py")
        text = current.replace("projects = " + profiled.toml_value(previous),
                               "projects = " + profiled.toml_value(updated))
        text = text.replace(f'[profiled_execution]\nrevision = {config["revision"]}\n',
                            f'[profiled_execution]\nrevision = {config["revision"] + 1}\n')
        path.write_text(text)
        self.prepared = self.dev.prepare()
        self.restart_server(recreate=True)
        return head, files

    def map_children(self, children):
        endpoint = f"{self.server}/api/projects/{self.dev.PROJECT}/submodules"
        for child in children:
            declaration = {"name": child["name"], "path": child["path"],
                           "keys": {"url": child["remote"]}}
            self.http(endpoint, {
                "path": child["path"], "declaration_sha256": hs.sha256(hs.canonical(declaration)),
                "child_project_id": child["project"], "repository_id": child["repository"],
                "binding_generation": 1})

    def updater(self, *args, **kwargs):
        return self.run(["env", "-u", "AQ_SERVER_IMAGE", "-u", "AQ_UPDATER_SPOOL",
                         os.environ["AQ_ROLLOUT_UPDATER"], "--config", str(self.work / "updater.toml"), *args],
                        **kwargs)

    def push_image(self, source, tag):
        self.run(["docker", "tag", source, tag], label="tag-rollout-image")
        self.run(["docker", "push", tag], label="push-rollout-image")
        self.session.host_images.append(tag)
        digests = json.loads(self.run(["docker", "image", "inspect", "--format", "{{json .RepoDigests}}", tag],
                                      label="rollout-image-digest"))
        repo = tag.rsplit(":", 1)[0]
        return next(digest for digest in digests if digest.startswith(repo + "@"))

    def prepare_release(self, ctx):
        registry_id = self.run(["docker", "run", "-d", "--rm", "-p", "127.0.0.1::5000", "registry:2"],
                               label="rollout-registry").strip()
        ctx.defer("remove disposable registry", lambda: self.run(
            ["docker", "stop", registry_id], label="stop-rollout-registry"))
        port = self.run(["docker", "port", registry_id, "5000"], label="rollout-registry-port").strip()
        self.wait("release registry", lambda: self.reachable(f"http://{port}/v2/"), 30)
        server = self.push_image(self.prepared["AQ_SERVER_IMAGE"], port + "/aq-server:rollout")
        worker = self.push_image(self.ids["images"][stack.RUNTIME_TARGET], port + "/aq-worker:rollout")
        before = self.compose("exec", "-T", "server", "aq-server", "readiness", label="before-upgrade")
        version = json.loads(before)["version"]
        release = self.work / "release"
        release.mkdir()
        revision = json.loads(before)["source_revision"]
        manifest = self.run(["docker", "run", "--rm", self.prepared["AQ_SERVER_IMAGE"], "manifest",
                             "--server-image", server, "--worker-image", worker, "--version", version,
                             "--source-revision", revision], label="rollout-release-manifest")
        (release / "manifest.json").write_text(manifest)
        keys = self.work / "signing"
        self.updater("test-keygen", str(keys), label="rollout-keygen")
        signature = self.updater("test-sign", "--key", str(keys / "secret.hex"),
                                 str(release / "manifest.json"), label="sign-rollout-release")
        (release / "manifest.sigstore.json").write_text(signature)
        tag = port + "/release:" + version
        (release / "Dockerfile").write_text("FROM scratch\nCOPY manifest.json manifest.sigstore.json /\n")
        self.run(["docker", "build", "-t", tag, str(release)], label="build-rollout-release", timeout=None)
        self.session.host_images.append(tag)
        self.run(["docker", "push", tag], label="push-rollout-release")
        config_env = self.work / "updater-compose.env"
        config_env.write_text("".join(f"{key}={value}\n" for key, value in self.prepared.items()
                                      if key not in ("AQ_SERVER_IMAGE", "AQ_UPDATER_SPOOL")))
        files = [hs.ROOT / "compose.yaml", hs.ROOT / "compose.dev.yaml", *self.compose_overrides]
        (self.work / "updater.toml").write_text(f"""
state_dir = {json.dumps(str(self.updater_state))}
backup_dir = {json.dumps(str(self.work / "backups"))}
release_repo = "{port}/release"
min_free_bytes = 0
maintenance_drain_secs = 1
expected_auth_mode = "dev"
[compose]
project_dir = {json.dumps(str(hs.ROOT))}
project_name = "{self.project}"
files = {json.dumps(list(map(str, files)))}
env_files = {json.dumps([str(config_env)])}
[verifier]
kind = "test_key"
public_key_hex = "{(keys / 'public.hex').read_text().strip()}"
""")
        return version, server

    def upgrade(self, ctx, task):
        version, image = self.prepare_release(ctx)
        old_container = self.compose("ps", "-q", "server", label="pre-upgrade-container").strip()
        if self.case == "upgrade-backup-restore":
            self.compose("stop", "aq-git", label="backup-with-custody-unavailable")
            try:
                self.updater("install", version, label="updater-unavailable-custody", check=False, timeout=180)
                outcome = self.commands[-1]
                ctx.equal(outcome["exit_code"], 1, "updater refuses an unverified source backup")
                ctx.check("backup failed" in (self.logs / "updater-unavailable-custody.log").read_text(),
                          "upgrade failed at the pre-upgrade backup step")
                ctx.equal(self.compose("ps", "-q", "server", label="after-refused-upgrade").strip(),
                          old_container, "failed backup kept the original server")
                ctx.equal(list((self.work / "backups").glob("*.dump")), [], "no dump-only backup remains")
                ctx.event("upgrade_refused_before_replacement", reason="source_custody_unavailable")
            finally:
                self.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "90", "aq-git",
                             label="restore-upgrade-custody")
        self.updater("install", version, label="updater-install", timeout=240)
        self.prepared["AQ_SERVER_IMAGE"] = image
        new_container = self.compose("ps", "-q", "server", label="post-upgrade-container").strip()
        ctx.check(new_container and new_container != old_container, "updater replaced the running server")
        dump, = (self.work / "backups").glob("*.dump")
        backup = str(uuid.UUID(dump.name.split("-lfs-", 1)[1].split("-", 1)[0]))
        rows = self.rows("SELECT json_build_object('receipt_id',receipt_id,'repository_id',repository_id) "
                         "FROM lfs_backup_references WHERE backup_id=:'p0' AND task_id=:'p1'",
                         backup, task, label="upgrade-dump-references")
        ctx.check(rows, "updater captured live references for the unpublished task")
        ctx.event("updater_captured_sources", backup=backup, image=image, references=rows, dump_bytes=dump.stat().st_size)
        return backup, dump

    def restore_dump(self, dump):
        self.compose("stop", "server", label="stop-before-dump-restore")
        self.compose("exec", "-T", "postgres", "psql", "-X", "-U", "agent_q", "-d", "postgres",
                     "-v", "ON_ERROR_STOP=1", "-c", "DROP DATABASE aq_server WITH (FORCE)",
                     "-c", "CREATE DATABASE aq_server OWNER aq_server", label="empty-restore-database")
        # Pass the archive as binary stdin. No reference capture or cache copy
        # occurs after the original PostgreSQL database is dropped.
        files = [hs.ROOT / "compose.yaml", hs.ROOT / "compose.dev.yaml", *self.compose_overrides]
        with dump.open("rb") as source:
            subprocess.run(["docker", "compose", *[a for f in files for a in ("-f", str(f))],
                            "exec", "-T", "postgres", "pg_restore", "--exit-on-error",
                            "-U", "agent_q", "-d", "aq_server"], stdin=source, check=True,
                           cwd=hs.ROOT, env={**os.environ, **self.prepared})
        self.restart_server(recreate=True)


def nodes(ctx, *, legacy=False):
    b = ctx.backend
    first, second = b.worker("worker-one"), b.worker("worker-two")
    ctx.check(first["node_id"] != second["node_id"], "independent enrolled nodes")
    ctx.check(first["repositories"] != second["repositories"], "independent repositories")
    ctx.defer("quiesce worker one", lambda: b.quiesce(first))
    ctx.defer("quiesce worker two", lambda: b.quiesce(second))
    b.runtime_profile(first, lfs_enabled=not legacy)
    b.start(first)
    ctx.event("worker_registered", node=first["node_id"], capabilities=b.features(first, lfs_enabled=not legacy))
    return first, second


def probe(ctx, task, worker, files, stage, *, lfs_source=False, finish=True):
    b = ctx.backend
    attempt = b.wait_running(task, worker)
    seen = b.observation("rollout")
    ctx.equal(attempt["node"], worker["node_id"], "assignment belongs to the intended worker")
    ctx.equal(seen["files"], files, "worker read the exact mounted child bytes")
    ctx.check(re.fullmatch("[0-9a-f]{40}", seen["checkpoint"]), "real worker checkpoint")
    if lfs_source:
        seen_lfs = b.secondary_access(worker, attempt, {"head": seen["checkpoint"]})
        ctx.equal(seen_lfs["materialized"], asset.facts(asset.secondary_bytes()), "verified LFS bytes")
        ctx.equal(seen_lfs["secondary_checkpoint"], 403, "read-only LFS grant cannot submit a checkpoint")
    ctx.event("stage_observed", stage=stage, task=task, worker=worker["node_id"],
              base=attempt["base"], files=seen["files"], checkpoint=seen["checkpoint"])
    if finish:
        pushed = b.finish_probe(attempt)
        ctx.check(b.descends(pushed, seen["checkpoint"]), "central task ref includes the worker's checkpoint")
        ctx.event("checkpoint_published_to_task_ref", task=task, head=pushed)
        b.retire_task(task)
    return attempt


def staged_rollout(ctx, *, readers_only=False):
    b = ctx.backend
    repo = b.repository("plain")
    first, second = nodes(ctx, legacy=True)
    ordinary = b.task(repo, "Ordinary rollout")
    probe(ctx, ordinary, first, {}, "ordinary")
    feature = b.task(repo, "Private LFS rollout", lfs_source=True)
    held = b.refusal(feature, "lfs_v1")
    ctx.equal(b.attempts(feature), [], "feature hold precedes assignment")
    ctx.event("reader_required", task=feature, refusal=held)
    b.start(second)
    ctx.event("worker_registered", node=second["node_id"], capabilities=b.features(second, lfs_enabled=True))
    probe(ctx, feature, second, {}, "lfs", lfs_source=True)
    b.quiesce(first)
    if not readers_only:
        staged_children(ctx, second, repo=repo, pins=True, mixed=True)


def staged_children(ctx, worker=None, *, repo=None, pins, mixed):
    b = ctx.backend
    if repo is None:
        repo = b.repository("plain")
    if worker is None:
        worker, _ = nodes(ctx)
    stages = []
    if pins:
        children = b.children(6)
        stages.extend([("single_child", children[:1]), ("six_children", children)])
    source = b.secondary
    lfs_child = dict(name="lfs", project=source["project_id"], repository=source["repository_id"],
                     remote=source["upstream"], head=source["head"], file=asset.SECONDARY_PATH,
                     digest=source["sha256"])
    if mixed:
        stages.append(("mixed", [lfs_child]))
    for stage, entries in stages:
        head, files = b.parent_with_children(entries, primary_lfs=stage == "mixed")
        b.map_children(entries)
        _, checks = b.http(f"{b.server}/api/projects/{b.dev.PROJECT}/submodules/check", {"commit": head})
        ctx.event("checked_child_pins", stage=stage, commit=head, check=checks)
        task = b.task(repo, f"Rollout {stage}")
        attempt = probe(ctx, task, worker, files, stage)
        ctx.equal(attempt["base"], head, "assigned the exact rolled-out parent revision")


def missing_access(ctx):
    b = ctx.backend
    repo = b.repository("plain")
    first, second = nodes(ctx)
    ordinary = b.task(repo, "Ordinary before missing child access")
    probe(ctx, ordinary, first, {}, "ordinary")
    children = b.children(1)
    head, files = b.parent_with_children(children)
    task = b.task(repo, "Wait for missing child mapping")
    held = b.refusal(task, "submodule_source")
    ctx.equal(b.attempts(task), [], "missing child mapping holds the task before an attempt")
    b.restart_server()
    ctx.event("server_rechecked_refusal", task=task, refusal=b.refusal(task, "submodule_source"), original=held)
    ctx.equal(b.attempts(task), [], "restart did not spend an attempt")
    b.map_children(children)
    attempt = probe(ctx, task, first, files, "access_restored", finish=False)
    ctx.equal(b.attempts(task), [attempt["attempt_id"]], "mapping change admitted the task once")
    invalid = b.grant(attempt, second)
    ctx.check(invalid["status"] in hs.REFUSED_STATUSES, "another worker cannot read the grant")
    ctx.event("grant_access_refused", status=invalid["status"], code=invalid.get("code"))
    b.finish_probe(attempt)
    b.retire_task(task)


def rollback_keeps_readers(ctx):
    b = ctx.backend
    repo = b.repository("plain")
    first, second = nodes(ctx)
    feature = b.task(repo, "In-flight LFS during rollback", lfs_source=True)
    predecessor = probe(ctx, feature, first, {}, "feature_before_rollback", lfs_source=True, finish=False)
    handoff = b.graceful_stop(first, predecessor)
    ctx.equal(handoff["reason"], lfs.smoke.HANDOFF_REASON, "owner stopped a real in-flight attempt")
    b.runtime_profile(first, lfs_enabled=False)
    b.machine_action(first, "worker.start")
    b.start(first)
    ctx.event("rollback_registered", node=first["node_id"], capabilities=b.features(first, lfs_enabled=False))
    held = b.task(repo, "New LFS work after rollback", lfs_source=True)
    ctx.event("new_feature_held", refusal=b.refusal(held, "lfs_v1"))
    ctx.equal(b.attempts(held), [], "rollback prevents new feature assignments")
    plain = b.task(repo, "Ordinary during rollback")
    probe(ctx, plain, first, {}, "ordinary_during_rollback")
    ctx.check(hs.directory_bytes(first["repositories"]) > 0, "rollback kept worker Git cache")
    b.start(second)
    remaining = {feature: "resumed_after_rollback", held: "new_feature_after_reenable"}
    while remaining:
        picked = b.wait("feature work on the capable worker",
                        lambda: next((task for task in remaining if any(
                            row["started"] and row["node"] == second["node_id"] for row in b.attempt_rows(task))),
                                     None), 120)
        after = probe(ctx, picked, second, {}, remaining.pop(picked), lfs_source=True)
        if picked == feature:
            ctx.equal(after["base"], handoff["checkpoint_oid"], "feature successor uses retained head")


def upgrade_case(ctx, *, cold=False):
    b = ctx.backend
    files = {}
    if cold:
        children = b.children(1)
        head, files = b.parent_with_children(children, custody=True)
        b.map_children(children)
        b.seed_base = head
        remote = children[0]["remote"]
        b.compose("exec", "-T", "aq-git", "mv", remote, remote + ".offline", label="pinned-child-upstream-offline")

    def preserve(ctx, task, first, second, receipt, seen):
        backup, dump = b.upgrade(ctx, task)
        if cold:
            b.restore_dump(dump)
        _, restored = b.http(b.server + f"{BACKUPS}/{backup}/restore", {})
        wanted = asset.facts(asset.versions()[1])
        ctx.check(any(ref["kind"] == "checkpoint" and wanted in ref["objects"]
                      for ref in restored["restored"]), "backup re-read the unpublished intermediate object")
        ctx.equal(hs.directory_bytes(second["repositories"]), 0, "successor repository cache still empty")
        ctx.event("backup_recovered_intermediate", backup=backup, restored_database=cold, object=wanted)

    def verify_children(ctx, _task, _first, _second, _receipt, _seen):
        if files:
            observed = b.observation("lfs-successor")
            ctx.equal(observed.get("children"), files, "cold worker mounted the pinned child A, upstream offline")
            ctx.event("cold_child_verified", hashes=files)

    lfs.unpublished_checkpoint(ctx, before_successor=preserve, after_successor=verify_children, secondary_backup=False)


def final_backup_expiry(ctx):
    def verify(ctx, task, first, second, receipt, seen):
        b = ctx.backend
        b.backup_secondary(ctx, task, first, second, expire=True)
        remaining = asset.versions()[1]
        recovered = b.retained_object(receipt, seen["revisions"]["revision-2"], asset.facts(remaining))
        ctx.equal(asset.facts(recovered), asset.facts(remaining), "the live primary checkpoint survived cleanup")
        ctx.event("live_consumer_restored_after_expiry", object=asset.facts(recovered))

    lfs.unpublished_checkpoint(ctx, after_successor=verify, secondary_backup=False)


CASES = [
    hs.Case("upgrade-backup-restore", upgrade_case),
    hs.Case("staged-rollout", staged_rollout),
    hs.Case("missing-access", missing_access),
    hs.Case("rollback-keeps-readers", rollback_keeps_readers),
    hs.Case("cold-restore", lambda ctx: upgrade_case(ctx, cold=True)),
    hs.Case("final-backup-expiry", final_backup_expiry),
]


# Explicit hosted partitions of staged-rollout. The default and the full
# staged-rollout command still exercise every transition on one stack.
PARTITIONS = [
    hs.Case("staged-readers", lambda ctx: staged_rollout(ctx, readers_only=True)),
    hs.Case("staged-pins", lambda ctx: staged_children(ctx, pins=True, mixed=False)),
    hs.Case("staged-mixed", lambda ctx: staged_children(ctx, pins=False, mixed=True)),
]


def run(requested, evidence, argv):
    # Each case has its own project, database, credentials and worker caches.
    # Hosted CI runs these in parallel from the same verified image artifacts.
    cases = hs.select(CASES + PARTITIONS if requested else CASES, requested, require_all=False)
    status = 0
    for case in cases:
        path = evidence if len(cases) == 1 else evidence / case.name
        fixtures = {**lfs.smoke.common_fixtures(), **lfs.smoke.image_fixtures(os.environ)}
        required = (*lfs.smoke.IMAGE_FIXTURE_NAMES, "git")
        if case.name in UPDATER_CASES:
            fixtures["updater"] = hs.Fixture("updater", lambda: None if
                                             shutil.which(os.environ.get("AQ_ROLLOUT_UPDATER", "")) else
                                             "AQ_ROLLOUT_UPDATER must name an aq-updater built with test-verifier")
            required = (*required, "updater")
        live = hs.Case(case.name, case.run, fixtures=required)
        runner = hs.Runner([live], fixtures, Backend(case.name, evidence_dir=path), path, require_all=True, argv=argv)
        runner.record.update(kind="git_rollout_drill", mode="real")
        # The development stack sets process environment for its own scripts.
        # A local all-cases run must start each stack with the caller's inputs.
        environment = dict(os.environ)
        try:
            result = runner.run([case.name])
        finally:
            os.environ.clear()
            os.environ.update(environment)
        status |= result
        if result:
            for line in lfs.smoke.failure_annotations(runner.record):
                print(line, file=sys.stderr)
        print(f"{case.name}: {runner.record['outcome']} ({path / 'evidence.json'})")
    return status
