#!/usr/bin/env python3
"""The host commands of `server.deploy` and `server.restart` for a Compose server and its supervisor fleet.

Usage: release.py --config FILE build|activate|restart|rollback|refresh|check

aq-host-control runs the first five with the AQ_HOST_* variables
(docs/operations/host-control.md, "Release scripts"). Every host path and name
comes from FILE (deploy/release.example.toml).

build     qualify the commit and prepare its server and fleet images; nothing live changes
activate  back up the database, recreate the central aq-git if the release pins another
          build of it, switch the server, then roll the fleet
rollback  put back the server, aq-git, the fleet and, when a migration ran, the database
restart   recreate the server on the image it runs
refresh   copy the live release's scripts and aq-host-control into scripts_dir/<commit>
check     load the configuration and every sibling script (read-only)
"""
import argparse
import contextlib
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))  # `python3 -I` leaves it out
sys.dont_write_bytecode = True
from roll import doc, inspect, load_config, lock, out, require, write  # noqa: E402
import roll  # noqa: E402

REVISION = "org.opencontainers.image.revision"
FEATURES = "io.agent-q.supervisor-features"
STATE_FORMAT = "io.agent-q.state-format"
# The release's copy of these scripts in the server image (Dockerfile).
IMAGE_SCRIPTS = "/usr/share/agent-q/host-control"
# compose.yaml's central aq-git service runs the server image, which carries the aq-git build it pins.
GIT_SERVICE = "aq-git"
GIT_PIN = "/usr/share/agent-q/git-candidate.json"
GIT_BUILD = "/usr/share/agent-q/aq-git-build.json"
GIT_SOCKET = "/run/aq-git/central.sock"
NATIVE_CLOSURE = ("/opt/claude/claude", "/opt/aq/bin/codex", "/opt/aq/bin/codex-code-mode-host",
                  "/opt/aq/bin/codex-path/rg", "/opt/aq/bin/codex-resources/bwrap")


def sibling(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), HERE / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


deploy = sibling("deploy")
release_pair = sibling("release-pair")


def image(ref):
    return json.loads(out("docker", "image", "inspect", ref))[0]


def label(record, name):
    return (record["Config"].get("Labels") or {}).get(name)


def stage(name):
    print(f"stage: {name}", flush=True)


def approved_manager(current, server, fleet, sha):
    """The fleet manager's configuration for the new pair: only the deployment tuple changes.

    The expected feature set is the server image's own label; the fleet must match it."""
    features = label(server, FEATURES)
    require(label(server, REVISION) == label(fleet, REVISION) == sha, "Mismatched deployment revisions")
    require(features is not None and label(fleet, FEATURES) == features,
            f"The fleet image's features {label(fleet, FEATURES)!r} differ from the server image's {features!r}")
    runtime = dict(current["recovery"]["runtime"], revision=sha, features=features,
                   server_image=server["Id"], supervisor_image=fleet["Id"])
    return dict(current, image=fleet["Id"], service=dict(current["service"], image_digest=fleet["Id"]),
                recovery=dict(current["recovery"], runtime=runtime))


class WorkRecorded(RuntimeError):
    pass


class Release:
    def __init__(self, cfg, config_path, operation):
        self.cfg, self.config_path, self.operation = cfg, config_path, operation
        self.stage = cfg.state_dir / "operations" / str(operation)
        self.stage.mkdir(parents=True, exist_ok=True)
        self.log = self.stage / "activation.log"
        self.manager = cfg.fleet_dir / "manager.json"
        self.db = deploy.Host(SimpleNamespace(postgres=cfg.postgres_container, command_timeout_secs=60,
                                              backup_timeout_secs=1800))

    def registry(self, sha):
        return f"{release_pair.IMAGES['server']}:sha-{sha}"

    def fleet_tag(self, sha):
        return f"{self.cfg.supervisor_image}:lrs-{sha[:12]}"

    def server(self):
        return inspect(self.cfg.server_container)

    def preflight(self, config):
        subprocess.run([sys.executable, str(self.cfg.fleet_dir / "manager.py"), str(config), "preflight"], check=True)

    # --------------------------------------------------------------- build

    def request(self, kind, target):
        control = roll.aq(self.cfg, "server", "status")["control"]
        row = control.get("open_operation") or {}
        require((row.get("operation_id"), row.get("kind"), row.get("state"), row.get("commit"))
                == (str(self.operation), kind, "requested", target),
                "Spool request does not match the active AQ server operation")
        return control

    def qualify(self, sha):
        require(re.fullmatch("[0-9a-f]{40}", sha), "Invalid commit")
        mirror = self.cfg.repository
        subprocess.run(["git", "-c", f"safe.directory={mirror}", "-C", str(mirror), "merge-base", "--is-ancestor",
                        sha, "refs/remotes/origin/main"], check=True)
        for workflow in ("ci", "server-image"):
            runs = json.loads(out("gh", "run", "list", "-R", release_pair.REPOSITORY, "--commit", sha, "--event", "push",
                                  "--branch", "main", "--workflow", workflow, "--limit", "1",
                                  "--json", "headSha,status,conclusion"))
            require(runs and runs[0] == {"headSha": sha, "status": "completed", "conclusion": "success"},
                    f"Protected main {workflow} is not successful")

    @contextlib.contextmanager
    def registry_login(self):
        # A service cannot use an interactive credential helper: log in for this step only.
        with tempfile.TemporaryDirectory(dir="/dev/shm", prefix="aq-release-registry-") as directory:
            previous = os.environ.get("DOCKER_CONFIG")
            os.environ["DOCKER_CONFIG"] = directory
            try:
                token = subprocess.check_output(["gh", "auth", "token", "--hostname", "github.com"])
                subprocess.run(["docker", "login", "ghcr.io", "-u", "x", "--password-stdin"], input=token,
                               check=True, stdout=subprocess.DEVNULL)
                yield
            finally:
                if previous is None:
                    os.environ.pop("DOCKER_CONFIG")
                else:
                    os.environ["DOCKER_CONFIG"] = previous

    def candidate(self, sha):
        ref = self.registry(sha)
        out("docker", "pull", "--quiet", ref)
        record = image(ref)
        require(label(record, REVISION) == sha, "Published image revision mismatch")
        require(any(d.startswith(release_pair.IMAGES["server"] + "@sha256:") for d in record["RepoDigests"]),
                "Published manifest digest missing")
        return record

    def prepare_fleet(self, sha, installed, server):
        """Compose the fleet image: the published base plus the native tools of the `installed` fleet."""
        features = label(server, FEATURES)
        stage("verify the published pair")
        pair = release_pair.pull_release(sha, features)
        require(pair["server_id"] == server["Id"], "Published receipt and server candidate differ")
        base = out(sys.executable, "-I", HERE / "release-images.py", "supervisor-base", "--commit", sha,
                   "--server-image", pair["server_ref"], "--features", features)
        require(base == pair["supervisor_base_ref"], "Signed base and protected workflow receipt differ")
        stage("compose the fleet image")
        # A Dockerfile cannot name a local image by its ID.
        native = f"{self.cfg.supervisor_image}:installed"
        out("docker", "tag", installed, native)
        tag = self.fleet_tag(sha)
        with tempfile.TemporaryDirectory() as empty:
            subprocess.run(["docker", "build", "--builder", "default", "--progress=plain",
                            "-f", str(HERE / "Dockerfile.supervisor-release"), "--build-arg", f"NATIVE_IMAGE={native}",
                            "--build-arg", f"SUPERVISOR_BASE_IMAGE={base}", "-t", tag, empty], check=True)
        fleet = image(tag)
        stage("verify the fleet image")
        lines = out("docker", "run", "--rm", "--network=none", "--read-only", "--pull=never", "--user", "10001:10001",
                    "--entrypoint", "sha256sum", installed, *NATIVE_CLOSURE).splitlines()
        closure = {path: digest for digest, path in (line.split(None, 1) for line in lines)}
        require(tuple(closure) == NATIVE_CLOSURE, "Installed native closure is incomplete")
        release_pair.verify_fleet(pair["supervisor_base_id"], fleet["Id"], closure)
        return fleet

    def build(self):
        sha = os.environ["AQ_HOST_COMMIT"]
        stage("qualify the commit")
        previous = self.request("deploy", sha)["source_revision"]
        require(previous == os.environ["AQ_HOST_PREVIOUS_COMMIT"], "Prior boot changed")
        self.qualify(sha)
        current, before = self.server(), self.manager.read_bytes()
        require(label(current, REVISION) == previous, "The server container is not the server that answers")
        fleet = json.loads(before)
        runtime = fleet["recovery"]["runtime"]
        # The record can trail the live server (a server swapped by hand, a rollout cut short). That is
        # no reason to refuse: this deploy rolls both, which is what makes them agree again.
        paired = (runtime["server_image"], runtime["revision"]) == (current["Image"], previous)
        if not paired:
            print(f"The fleet is recorded for {runtime['revision']}, the server runs {previous}: "
                  "this deploy brings them together", flush=True)
        with self.registry_login():
            stage("pull the server image")
            candidate = self.candidate(sha)
            require(int(label(candidate, STATE_FORMAT)) >= self.db.database_format(),
                    "Candidate cannot read the current database format")
            approved = None
            if sha != previous or not paired:
                approved = approved_manager(fleet, candidate, self.prepare_fleet(sha, fleet["image"], candidate), sha)
                write(self.stage / "approved.json", json.dumps(approved, indent=2) + "\n")
        write(self.stage / "before.json", before)
        write(self.stage / "plan.json", json.dumps({
            "previous": previous, "target": sha, "old_image": current["Image"], "new_image": candidate["Id"],
            "fleet_id": approved and approved["image"], "old_format": self.db.database_format(),
            "previous_ref": current["Config"]["Image"]}))
        print("Protected server and supervisor artifacts qualified", sha, flush=True)

    # -------------------------------------------------------------- server

    def get(self, url, timeout=6, tries=1):
        for attempt in range(tries):
            try:
                with urllib.request.urlopen(url, timeout=timeout) as response:
                    return json.load(response)
            except (OSError, ValueError):
                if attempt == tries - 1:
                    raise
                time.sleep(3)

    def online_nodes(self, since=None, tries=1):
        machines = self.get(self.cfg.origin + "/api/v1/swarm/allocations", tries=tries)["data"]["machines"]
        return {n["node_id"] for m in machines for n in m["nodes"]
                if n["health"] == "online" and (since is None or datetime.fromisoformat(n["last_seen_at"]) > since)}

    def worker_listener(self):
        with contextlib.suppress(OSError, ValueError):
            return self.get(self.cfg.worker_origin + "/healthz", 3, tries=12).get("status") == "ok"
        return False

    def worker_port(self, container):
        """Whether Docker published the worker port. Docker Desktop can report no binding while it forwards."""
        port = str(urlsplit(self.cfg.worker_origin).port)
        actual = [b for bindings in container["NetworkSettings"]["Ports"].values() for b in bindings or []]
        return any(b["HostPort"] == port for b in actual) or self.worker_listener()

    def compose_up(self, container):
        labels = container["Config"]["Labels"]
        command = ["docker", "compose", "--project-name", labels["com.docker.compose.project"],
                   "--project-directory", labels["com.docker.compose.project.working_dir"]]
        for file in labels["com.docker.compose.project.config_files"].split(","):
            command += ["-f", file]
        subprocess.run([*command, "up", "-d", "--no-deps", "--no-build", "--pull", "never", "--force-recreate", "--wait",
                        "--wait-timeout", "600", labels["com.docker.compose.service"]],
                       check=True, env={**os.environ, **doc(self.cfg.compose_environment)}, timeout=900)

    def point_compose_at(self, ref, container=None):
        """Name `ref` as the image of the service of `container` (the server's when not given)."""
        override = self.cfg.compose_override
        require(not override.is_symlink(), "The Compose override is a symlink")
        text = override.read_text()
        service = label(container or self.server(), "com.docker.compose.service")
        # The service's own image line: the first one before the next service.
        found = re.search(rf"(?m)^  {re.escape(service)}:\n(?:(?!^  \S).*\n)*?    image: (\S+)\n", text)
        require(found, f"No image line of the service {service} in {override}")
        write(override, text[:found.start(1)] + ref + text[found.end(1):], override.stat().st_mode & 0o777)

    def git(self):
        """The central aq-git container of the server's Compose project."""
        project = label(self.server(), "com.docker.compose.project")
        found = out("docker", "ps", "-aq", "--filter", f"label=com.docker.compose.project={project}",
                    "--filter", f"label=com.docker.compose.service={GIT_SERVICE}").split()
        require(len(found) == 1, f"The Compose project {project} has {len(found)} {GIT_SERVICE} containers, not one")
        return inspect(found[0])

    def git_pin(self, ref):
        """The aq-git build the image `ref` pins; None for an image that names none."""
        with contextlib.suppress(subprocess.CalledProcessError, ValueError):
            return json.loads(out("docker", "run", "--rm", "--network=none", "--read-only", "--pull=never",
                                  "--entrypoint", "cat", ref, GIT_PIN))

    def git_credentials(self, container):
        """The labels of the credential profiles that the running aq-git can push and fetch with."""
        reply = json.loads(out("docker", "exec", container["Id"], "aq-git", "--socket", GIT_SOCKET, "--json", "capabilities"))
        return set(reply["result"]["git"].get("credential_profile_labels", []))

    def refresh_git(self, ref):
        """Recreate the central aq-git on `ref` when that image pins another aq-git build than the one running.

        While it restarts an agent's fetch or push is refused as unavailable; the same clone and grant work
        again afterwards (aq-server test `a_node_fetches_and_pushes_again_after_aq_git_restarts`). aq-git
        forgets its admission limits; the server hands them over again within a minute."""
        running, wanted = self.git(), self.git_pin(ref)
        require(wanted, f"The release image names no aq-git build ({GIT_PIN})")
        if self.git_pin(running["Image"]) == wanted:
            return
        stage("refresh the central aq-git")
        labels = set()
        with contextlib.suppress(subprocess.CalledProcessError, ValueError):  # a broken aq-git may be replaced
            labels = self.git_credentials(running)
        write(self.stage / "git-before", running["Config"]["Image"])
        self.point_compose_at(ref, running)
        self.compose_up(running)
        # "Recreated" is not "running": a host mount over the binary would keep the old aq-git serving.
        container = self.git()
        build = json.loads(out("docker", "exec", container["Id"], "cat", GIT_BUILD))
        binary = out("docker", "exec", container["Id"], "sha256sum", "/usr/local/bin/aq-git").split()[0]
        require(binary == build["binary_sha256"],
                "aq-git does not run the build its image carries: remove the host mount that replaces /usr/local/bin/aq-git")
        # Without its credential profiles aq-git is healthy and cannot reach a remote: no result is delivered.
        lost = labels - self.git_credentials(container)
        require(not lost, f"aq-git lost its credential profiles {', '.join(sorted(lost))}: set AQ_GIT_CREDENTIAL_PROFILES")
        print("aq-git up at", build["source_revision"], flush=True)

    def restore_git(self):
        """Put back the aq-git image a refresh of this operation replaced."""
        before = self.stage / "git-before"
        if not before.exists():
            return
        running = self.git()
        self.point_compose_at(before.read_text(), running)
        if running["Config"]["Image"] != before.read_text():
            self.compose_up(running)

    def switch_server(self, ref, sha):
        """Recreate only the server on `ref` and see it and its worker port up."""
        self.point_compose_at(ref)
        for _ in range(2):
            self.compose_up(self.server())
            container = self.server()
            require(label(container, REVISION) == sha, "The recreated server has another revision")
            if self.worker_port(container):
                break
            print("Docker omitted the worker port; recreating the same server image once", flush=True)
        require(self.worker_listener(), f"The worker listener does not answer on {self.cfg.worker_origin}")
        print("Server up at", sha, flush=True)
        return datetime.fromisoformat(container["State"]["StartedAt"])

    def switch_server_and_workers(self, ref, sha):
        """The same, and see the workers that were online report to the new process."""
        try:
            before = self.online_nodes(tries=10)
        except (OSError, ValueError) as error:
            print(f"server API unreachable ({error}): no online workers to verify", flush=True)
            before = set()
        started, missing = self.switch_server(ref, sha), before
        for _ in range(36):
            with contextlib.suppress(OSError, ValueError):
                missing = before - self.online_nodes(started)
                if not missing:
                    break
            time.sleep(5)
        # One machine that went to sleep says nothing about the release; none back does.
        require(not before or missing != before, "No worker that was online reported again after the restart")
        print(len(before) - len(missing), "of", len(before), "online workers are back", *sorted(missing), flush=True)

    @contextlib.contextmanager
    def logged(self):
        """Everything this step and its children print goes to the operation's activation log."""
        with self.log.open("a") as log:
            saved = os.dup(1), os.dup(2)
            sys.stdout.flush()
            os.dup2(log.fileno(), 1)
            os.dup2(log.fileno(), 2)
            try:
                yield
            except Exception as error:
                print(f"error: {error}", flush=True)
                raise
            finally:
                sys.stdout.flush()
                os.dup2(saved[0], 1)
                os.dup2(saved[1], 2)
                os.close(saved[0])
                os.close(saved[1])

    def roll_fleet(self, direction):
        subprocess.run([sys.executable, str(HERE / "roll.py"), str(self.config_path), str(self.stage), direction], check=True)

    def activate(self):
        plan = doc(self.stage / "plan.json")
        self.request("deploy", plan["target"])
        with lock(self.cfg.server_lock), lock(self.cfg.fleet_dir / "maintenance.lock"):
            ref = self.registry(plan["target"])
            require(self.server()["Image"] == plan["old_image"] and image(ref)["Id"] == plan["new_image"],
                    "A different release now owns the server")
            require(doc(self.stage / "before.json") == doc(self.manager), "Fleet configuration changed after build")
            require(plan["fleet_id"] is None or image(self.fleet_tag(plan["target"]))["Id"] == plan["fleet_id"],
                    "The prepared fleet image changed before activation")
            with self.logged():
                stage("back up the database")
                self.cfg.backups_dir.mkdir(parents=True, exist_ok=True)
                dump = self.cfg.backups_dir / f"agent_q-before-{int(time.time())}.dump"
                self.db.backup(dump)
                write(self.stage / "backup", str(dump))
                write(self.stage / "activation-started", "1")
                self.refresh_git(ref)
                stage("switch the server")
                self.switch_server_and_workers(ref, plan["target"])
                if plan["fleet_id"]:
                    stage("roll the supervisor fleet")
                    self.preflight(self.stage / "approved.json")
                    self.roll_fleet("roll")
                self.preflight(self.manager)

    def restart(self):
        revision = self.request("restart", None)["source_revision"]
        with lock(self.cfg.server_lock):
            current = self.server()
            require(label(current, REVISION) == revision, "Running image changed")
            with self.logged():
                self.switch_server_and_workers(current["Config"]["Image"], revision)

    # ------------------------------------------------------------ rollback

    def verify_database_access(self, restored, sql):
        # A restore under another name does not replay database privileges. Give the playbook engine its
        # bootstrap grant there, and refuse the switch if any privilege differs from the live database.
        read = self.db.psql
        require(read(restored, "SELECT pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname='aq_playbooks'")
                == "aq_playbook", "Restored playbook namespace owner differs")
        sql("postgres", f"GRANT CREATE ON DATABASE {restored} TO aq_playbook")
        acl = """SELECT COALESCE(jsonb_agg(to_jsonb(a) ORDER BY grantor,grantee,privilege_type,is_grantable)::text,'[]')
                 FROM pg_database d CROSS JOIN LATERAL aclexplode(COALESCE(d.datacl,acldefault('d', d.datdba))) a
                 WHERE d.datname=current_database()"""
        require(read(restored, acl) == read(deploy.DATABASE, acl), "Restored database privileges differ")
        sql(restored, "BEGIN; SET LOCAL ROLE aq_playbook; CREATE SCHEMA IF NOT EXISTS aq_playbooks; ROLLBACK")

    def restore_database(self, dump, old_format):
        # Restore into an unused database first. The failed deploy's database and its writes stay
        # available after the transactional rename.
        live, read = deploy.DATABASE, self.db.psql
        restored, retained = f"aq_restore_{self.operation.hex}", f"aq_failed_{self.operation.hex}"

        def sql(database, statement):
            self.db.run(["docker", "exec", self.cfg.postgres_container, "sh", "-c", deploy.PG_ENV, "sh", "psql", "-XAtw",
                         "-v", "ON_ERROR_STOP=1", "-U", live, "-d", database, "-c", statement])
        sql("postgres", f"CREATE DATABASE {restored} TEMPLATE template0")
        with dump.open("rb") as stream:
            self.db.run(["docker", "exec", "-i", self.cfg.postgres_container, "sh", "-c", deploy.PG_ENV, "sh", "pg_restore",
                         "--exit-on-error", "-w", "-U", live, "-d", restored], stdin=stream, timeout=1800)
        require(read(restored, "SELECT value FROM meta WHERE key='state_format_version'") == str(old_format),
                "Isolated rollback snapshot failed the format check")
        require(read(restored, "SELECT count(*) FROM server_operations "
                               f"WHERE operation_id='{self.operation}' AND state='requested'") == "1",
                "Rollback snapshot lacks this accepted deployment")
        self.verify_database_access(restored, sql)
        # A restore erases what the migrated server recorded, attempts that still run on workers
        # included. Restore only when no attempt was created or advanced since the snapshot.
        progress = ("SELECT count(*)::text || chr(47) || COALESCE(sum(record_revision),0)::text "
                    "FROM execution_attempts")
        if read(live, progress) != read(restored, progress):
            sql("postgres", f"DROP DATABASE {restored}")
            raise WorkRecorded("Attempts were recorded after the rollback snapshot; the database is not "
                               "restored and the migrated release stays. Fix forward.")
        sql("postgres", f"ALTER DATABASE {live} ALLOW_CONNECTIONS false")
        try:
            sql("postgres", f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='{live}'")
            sql("postgres", f"BEGIN; ALTER DATABASE {live} RENAME TO {retained}; "
                            f"ALTER DATABASE {restored} RENAME TO {live}; COMMIT")
        except Exception:
            sql("postgres", f"ALTER DATABASE {live} ALLOW_CONNECTIONS true")
            raise
        write(self.stage / "retained-database", retained)

    def rollback(self):
        plan = doc(self.stage / "plan.json")
        require(os.environ["AQ_HOST_COMMIT"] == plan["previous"], "Unexpected rollback target")
        with lock(self.cfg.server_lock), lock(self.cfg.fleet_dir / "maintenance.lock"):
            running = self.server()["Image"]
            if not (self.stage / "activation-started").exists():
                require(running == plan["old_image"], "Unrelated host change")
                return
            require(running in (plan["old_image"], plan["new_image"]), "A different deployment owns this server")
            require(image(plan["previous_ref"])["Id"] == plan["old_image"], "Previous image tag changed")
            with self.logged():
                stage("roll back")
                container = self.cfg.server_container
                if self.db.database_format() > plan["old_format"]:
                    dump = Path((self.stage / "backup").read_text())
                    require(dump.is_file(), "Missing verified migration rollback snapshot")
                    out("docker", "stop", container)
                    try:
                        self.restore_database(dump, plan["old_format"])
                    except WorkRecorded:
                        out("docker", "start", container)
                        raise
                # The server first: it may be stopped. An aq-git that cannot be put back fails the
                # rollback, but must keep neither the server nor the fleet from it.
                self.switch_server(plan["previous_ref"], plan["previous"])
                try:
                    self.restore_git()
                finally:
                    if plan["fleet_id"]:
                        self.roll_fleet("restore")

    # ------------------------------------------------------------- scripts

    def refresh(self):
        """The live release's own scripts and daemon, checked, as scripts_dir/<commit>.

        It only adds a copy: aq-host-control chooses when a copy is used."""
        sha, server = os.environ["AQ_HOST_COMMIT"], self.server()
        require(label(server, REVISION) == sha, "Another release is live")
        target = self.cfg.scripts_dir / sha
        if target.exists():
            return
        target.parent.mkdir(parents=True, exist_ok=True)
        container = out("docker", "create", "--network", "none", server["Image"])
        with tempfile.TemporaryDirectory(dir=target.parent, prefix=".new-") as staged:
            copy = Path(staged) / "copy"
            try:
                out("docker", "cp", f"{container}:{IMAGE_SCRIPTS}", copy)
            finally:
                out("docker", "rm", container)
            subprocess.run([sys.executable, str(copy / "release.py"), "--config", str(self.config_path), "check"], check=True)
            os.rename(copy, target)
        print("Installed the host scripts of", sha, flush=True)


def check(cfg):
    for name in ("roll", "log-build", "release-images", "worker-rollout", "watchdog"):
        sibling(name)
    require((HERE / "Dockerfile.supervisor-release").is_file(), "Dockerfile.supervisor-release is missing")
    require(all(shutil.which(tool) for tool in ("docker", "gh", "git")), "docker, gh and git must be on PATH")
    doc(cfg.fleet_dir / "manager.json")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", type=Path, required=True)
    actions = ("build", "activate", "restart", "rollback", "refresh")
    parser.add_argument("action", choices=(*actions, "check"))
    args = parser.parse_args()
    os.umask(0o077)
    cfg = load_config(args.config)
    if args.action == "check":
        return check(cfg)
    getattr(Release(cfg, args.config.absolute(), uuid.UUID(os.environ["AQ_HOST_OPERATION_ID"])), args.action)()


if __name__ == "__main__":
    main()
