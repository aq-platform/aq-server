#!/usr/bin/env python3
"""Move the supervisor fleet to a release (`roll`), or back (`restore`).

Usage: roll.py CONFIG STAGE roll|restore

release.py runs this for one host-control operation and keeps its output in the
operation's activation log. STAGE holds that operation's `before.json` (the
fleet manager's configuration before it) and `approved.json` (the one for the
new release). One canary is upgraded and must process its inbox and run a
command before the fleet configuration changes. A canary that does not prints
the `aq-rollout-failure:` line docs/operations/host-control.md describes.
"""
import contextlib
import fcntl
import json
import os
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid
from pathlib import Path
from types import SimpleNamespace

PATHS = {"state_dir", "scripts_dir", "server_lock", "backups_dir", "repository", "compose_override",
         "compose_environment", "fleet_dir", "aq"}
NAMES = {"server_container", "postgres_container", "origin", "worker_origin", "supervisor_image", "fleet_service"}


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def load_config(path):
    """The host's names and paths; see deploy/release.example.toml."""
    values = tomllib.loads(Path(path).read_text())
    differ = sorted(values.keys() ^ (PATHS | NAMES))
    require(not differ, f"{path}: missing or unknown keys: {', '.join(differ)}")
    require(all(Path(values[key]).is_absolute() for key in PATHS), f"{path}: every path must be absolute")
    return SimpleNamespace(**{k: Path(v) if k in PATHS else v for k, v in values.items()})


def out(*args, data=None):
    return subprocess.run(list(map(str, args)), input=data, stdout=subprocess.PIPE, text=True, check=True).stdout.strip()


def doc(path):
    return json.loads(path.read_bytes())


def write(path, value, mode=0o600):
    """Replace `path` as a whole: a reader never sees half a file."""
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as f:
        os.fchmod(f.fileno(), mode)
        f.write(value.encode() if isinstance(value, str) else value)
        f.flush()
        os.fsync(f.fileno())
    os.replace(f.name, path)


@contextlib.contextmanager
def lock(path):
    with path.open("a") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        yield


def inspect(name):
    return json.loads(out("docker", "inspect", name))[0]


def aq(cfg, *command, params=None, operation=None):
    args = [cfg.aq, "--local", "--origin", cfg.origin, *command]
    if operation:
        args += ["--operation-id", operation]
    if params is not None:
        args += ["--params-file", "-"]
    return json.loads(out(*args, data=None if params is None else json.dumps(params)))


def wait(check, what, tries=50):
    for _ in range(tries):
        with contextlib.suppress(subprocess.CalledProcessError):  # the server may be busy: read again
            if value := check():
                return value
        time.sleep(2)
    raise RuntimeError(what)


class Roll:
    def __init__(self, cfg, stage):
        self.cfg, self.stage = cfg, stage
        self.operation = uuid.UUID(stage.name)
        self.manager = cfg.fleet_dir / "manager.json"
        self.before, self.approved = doc(stage / "before.json"), doc(stage / "approved.json")

    def supervisors(self):
        return aq(self.cfg, "supervisor", "list", params={})["supervisors"]

    def supervisor(self, scope):
        return next(row for row in self.supervisors() if row["id"] == scope)

    def session(self, scope):
        return aq(self.cfg, "supervisor", "inspect", params={"conversation_id": scope})["session"]

    def id(self, scope, what):
        return uuid.uuid5(self.operation, f"{scope}-{what}")

    def enable(self, scope, value, revision, what="roll"):
        key = f"global.supervisors.{scope}.enabled"
        receipt = aq(self.cfg, "settings", "set", operation=self.id(scope, f"{what}-{value}-{revision}"),
                     params={"key": key, "value": value, "expected_revision": str(revision)})
        require((receipt["key"], receipt["previous_revision"], receipt["revision"])
                == (key, str(revision), str(revision + 1)), "Supervisor update returned an unexpected revision")

    def replace(self, scope, config):
        """The stopped controller of `scope`, on the image `config` names."""
        subprocess.run([sys.executable, str(self.cfg.fleet_dir / "manager.py"), str(config), "upgrade", scope], check=True)

    def install(self, config):
        """Make `config` the fleet manager's configuration, server image included."""
        with lock(self.manager.with_name("manager.json.lock")):
            require(doc(self.manager) in (self.before, self.approved), "Unrelated fleet change during the rollout")
            write(self.manager, config.read_bytes())
        subprocess.run(["systemctl", "--user", "restart", self.cfg.fleet_service], check=True)
        print("fleet manager restarted with", config.name, flush=True)

    # ------------------------------------------------------------- forward

    def upgrade(self, scope, before, canary=False):
        """Whether `scope` runs on the new image. A supervisor that was not running before its upgrade
        is upgraded all the same and reported: it must not block the deploy that may repair it."""
        name = self.approved["prefix"] + scope
        label = before["label"]
        row = self.supervisor(scope)
        require((row["profile"], row["project_id"]) == (before["profile"], before["project_id"]),
                f"{label}: profile or project changed during the rollout")
        unsound = None
        if inspect(name)["Image"] != self.approved["image"]:
            if row["enabled"]:
                require(row["revision"] == before["revision"], f"{label}: its control changed during the rollout")
                try:
                    # Just after the server restart a healthy controller may not have reported yet.
                    wait(lambda: self.supervisor(scope)["phase"] == "running", f"{label}: not running before its upgrade")
                except RuntimeError:
                    if canary:
                        raise
                    unsound = self.supervisor(scope)["phase"] or "in no phase"
                session = self.session(scope)
                write(self.initial(scope), json.dumps({k: session.get(k) for k in ("instance_id", "inbox_cursor")}))
                self.enable(scope, False, row["revision"])
            print("Graceful stop", label, flush=True)
            out("docker", "stop", "--timeout", "-1", name)
            state = inspect(name)["State"]
            require(state["Status"] == "exited" and state["ExitCode"] == 0,
                    f"{label}: stopped as {state['Status']} with exit code {state['ExitCode']}")
            wait(lambda: self.session(scope)["phase"] == "stopped", f"{label}: its session never reported the stop")
            self.replace(scope, self.stage / "approved.json")
        row = self.supervisor(scope)
        if not row["enabled"]:
            require(row["revision"] == before["revision"] + 1, f"{label}: its control changed during the rollout")
            self.enable(scope, True, row["revision"])

        def healthy():
            session = self.session(scope)
            return session["phase"] == "running" and session["cli_session_id"] and not session["last_error"]
        if unsound:
            self.report(scope, f"{label} was {unsound}, not running, before its upgrade. "
                        "It was upgraded all the same and is not verified: inspect it.")
            return False
        wait(healthy, f"{label}: the upgraded controller reported no healthy native session")
        print("Running", label, flush=True)
        return True

    def report(self, scope, body):
        """To the activation log and to the installation's supervisors; the rollout goes on."""
        print("aq-rollout-note:", body, flush=True)
        with contextlib.suppress(subprocess.CalledProcessError):  # a message that cannot be sent stops nothing
            for row in self.supervisors():
                if row["enabled"] and not row["project_id"]:
                    aq(self.cfg, "supervisor", "nudge", operation=self.id(scope, "unverified-" + row["id"]),
                       params={"conversation_id": row["id"], "body": f"Deployment {self.operation}: {body}"})

    def initial(self, scope):
        return self.stage / f"{scope}.initial"

    def prove(self, scope):
        """The upgraded supervisor reads its inbox and runs a command."""
        if not self.initial(scope).exists():
            # On the new image before this operation (a rollout cut short): only its inbox has to move.
            write(self.initial(scope), json.dumps(
                {"instance_id": None, "inbox_cursor": self.session(scope)["inbox_cursor"]}))
        aq(self.cfg, "supervisor", "nudge", operation=self.id(scope, "nudge"), params={
            "conversation_id": scope, "body": "Deployment verification: read your queued messages and inspect the "
            "current queue for your scope. Continue the existing work and keep its pending decisions."})
        initial = doc(self.initial(scope))
        checks = {}

        def proven():
            checks.clear()
            checks["supervisor_read"] = False
            row, session = self.supervisor(scope), self.session(scope)
            cursor, started = session.get("inbox_cursor"), session.get("started_at_ms")
            last = (row.get("last_command") or {}).get("recorded_at_ms")
            checks.update({
                "supervisor_read": True, "enabled": row.get("enabled") is True, "running": session.get("phase") == "running",
                "error_clear": not session.get("last_error"),
                "new_instance": session.get("instance_id") not in (None, initial["instance_id"]),
                "cursor_advanced": isinstance(cursor, int) and cursor > initial["inbox_cursor"],
                "fresh_command": isinstance(last, int) and isinstance(started, int) and last > started})
            return all(checks.values())
        try:
            # The host may batch system nudges for ten minutes once its hourly input budget is used.
            wait(proven, "Fresh inbox processing and native tool use were not seen", tries=450)
        except RuntimeError:
            failed = next(name for name, passed in checks.items() if not passed)
            print("checks", json.dumps(checks))
            print("aq-rollout-failure:", json.dumps(
                {"probe": failed, "scope": scope, "canary": self.approved["prefix"] + scope}), flush=True)
            raise SystemExit(1) from None
        print("Inbox processing verified", scope, flush=True)

    def roll(self):
        path = self.stage / "scopes.json"
        if not path.exists():
            keys = ("enabled", "revision", "profile", "project_id", "label")
            write(path, json.dumps({row["id"]: {k: row[k] for k in keys} for row in self.supervisors()}, indent=2))
        scopes = {scope: row for scope, row in doc(path).items() if row["enabled"]}
        projects = sorted(scope for scope in scopes if scopes[scope]["project_id"])
        installation = [scope for scope in scopes if not scopes[scope]["project_id"]]
        canary = (projects or installation)[:1]
        for scope in canary:
            self.upgrade(scope, scopes[scope], canary=True)
            self.prove(scope)
        self.install(self.stage / "approved.json")
        for scope in [s for s in installation if s not in canary]:
            if self.upgrade(scope, scopes[scope]):
                self.prove(scope)
        for scope in [s for s in projects if s not in canary]:
            self.upgrade(scope, scopes[scope])

    # ---------------------------------------------------------------- back

    def restore(self):
        self.install(self.stage / "before.json")
        path = self.stage / "scopes.json"
        for scope, original in (doc(path) if path.exists() else {}).items():
            if not original["enabled"]:
                continue
            row = self.supervisor(scope)
            require((row["profile"], row["project_id"]) == (original["profile"], original["project_id"]),
                    "Supervisor ownership changed")
            name, revision = self.before["prefix"] + scope, row["revision"]
            if inspect(name)["Image"] != self.before["image"]:
                if row["enabled"]:
                    self.enable(scope, False, revision, "restore")
                    revision += 1
                out("docker", "stop", "--timeout", "-1", name)
                self.replace(scope, self.stage / "before.json")
                self.enable(scope, True, revision, "restore")
            elif not row["enabled"] and revision == original["revision"] + 1:
                # The rollout may have stopped it already, and Docker does not restart a stopped container.
                out("docker", "start", name)
                self.enable(scope, True, revision, "restore")


if __name__ == "__main__":
    os.umask(0o077)
    if len(sys.argv) != 4 or sys.argv[3] not in ("roll", "restore"):
        sys.exit(__doc__)
    getattr(Roll(load_config(sys.argv[1]), Path(sys.argv[2])), sys.argv[3])()
