#!/usr/bin/env python3
"""Bring PostgreSQL and the AQ server back when AQ cannot do it itself.

Usage: watchdog.py --config FILE [--check]

A systemd timer runs it (deploy/systemd/aq-watchdog.timer). Each run makes room on the disk
when it is short, then checks PostgreSQL, the server's readiness and event progress, in that
order, and restarts the first that has failed often enough, within the bounds in FILE
(deploy/watchdog.example.toml). It needs neither the server nor the database. It does nothing
while a host-control operation is open. Every action is logged with its reason, and the owner
is told through a Discord webhook. --check only reads FILE.
"""
import argparse
import contextlib
import fcntl
import json
import os
import re
import shutil
import socket
import subprocess
import tempfile
import time
import tomllib
import urllib.request
from pathlib import Path
from types import SimpleNamespace

# 0 switches each of these off.
NUMBERS = {"interval_secs": 60, "failures_before_restart": 3, "max_restarts": 3, "restart_window_secs": 3600,
           "min_free_gib": 32, "keep_dumps": 10, "max_event_lag_secs": 1800}
PATHS = {"state_file", "spool_dir", "server_lock", "disk_path", "backups_dir"}
COMMANDS = {"database_probe", "database_restart", "server_restart", "event_lag"}
OPTIONAL = {"webhook_file": None, "free_commands": [], "command_timeout_secs": 120}
DUMP = re.compile(r"agent_q-before-(\d+)\.dump")
# A probe's exit status for "alive but still starting": restarting would only start it over.
STARTING = 75
GIB = 2**30


def load_config(path):
    values = {**NUMBERS, **OPTIONAL, **tomllib.loads(Path(path).read_text())}
    differ = sorted(values.keys() ^ (NUMBERS.keys() | OPTIONAL.keys() | PATHS | COMMANDS | {"ready_url"}))
    if differ:
        raise ValueError(f"missing or unknown keys: {', '.join(differ)}")
    for key in NUMBERS:
        if type(values[key]) not in (int, float) or values[key] < 0:
            raise ValueError(f"{key} must be a number, 0 or more")
    if not values["command_timeout_secs"] > 0:
        raise ValueError("command_timeout_secs must be above 0")
    for argv in [*(values[key] for key in COMMANDS), *values["free_commands"]]:
        if not (isinstance(argv, list) and argv and all(isinstance(a, str) for a in argv)):
            raise ValueError("a command must be a list of words")
    for key in PATHS | ({"webhook_file"} if values["webhook_file"] else set()):
        values[key] = Path(values[key])
        if not values[key].is_absolute():
            raise ValueError(f"{key} must be an absolute path")
    for key in ("spool_dir", "disk_path", "backups_dir"):
        if not values[key].is_dir():
            raise ValueError(f"{key} is not a directory")
    return SimpleNamespace(**values)


def log(text):
    print(text, flush=True)


def run(argv, timeout):
    """The command's exit status and the end of its output."""
    try:
        done = subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, errors="replace", timeout=timeout)
    except subprocess.TimeoutExpired:
        return None, f"no answer in {timeout} s"
    except OSError as error:
        return None, str(error)
    return done.returncode, done.stdout.strip()[-300:]


def ready(url):
    """None when the server answers that it and its database are ready, else what it said."""
    try:
        with urllib.request.urlopen(url, timeout=10) as response:
            database = json.load(response).get("database")
        return None if database == "ok" else f"readiness says database {database}"
    except (OSError, ValueError, AttributeError) as error:
        return f"no readiness: {error}"


def send(webhook_file, text):
    """Whether `text` needs no further try. Never logs the webhook's address: it is a credential."""
    if webhook_file is None:
        return True
    try:
        body = json.dumps({"content": text[-1900:], "allowed_mentions": {"parse": []}}).encode()
        # Discord refuses urllib's own User-Agent.
        request = urllib.request.Request(webhook_file.read_text().strip(), body,
                                         {"Content-Type": "application/json", "User-Agent": "aq-watchdog/1"})
        with urllib.request.urlopen(request, timeout=20):
            return True
    except Exception as error:
        log(f"cannot send the notice, trying again next run: {type(error).__name__}")
        return False


@contextlib.contextmanager
def try_lock(path):
    """Whether we hold the lock that release.py holds while it changes the server."""
    with path.open("a") as file:
        try:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield False
        else:
            yield True


def names(folder):
    try:
        return {name for name in os.listdir(folder) if name.endswith(".json") and not name.startswith(".")}
    except FileNotFoundError:
        return set()


class Watchdog:
    def __init__(self, cfg, run=run, ready=ready, send=send, now=time.time, free=lambda p: shutil.disk_usage(p).free):
        self.cfg, self.ready, self.send, self.now = cfg, ready, send, now
        self.run = lambda argv: run(argv, cfg.command_timeout_secs)
        self.free = lambda: free(cfg.disk_path) / GIB
        # failures: bad checks in a row. restarts: their times. told: the trouble the owner knows of.
        self.state = {"last_run": 0, "failures": {}, "restarts": {}, "told": {}, "unsent": []}
        try:
            self.state.update(json.loads(cfg.state_file.read_text()))
        except FileNotFoundError:
            pass
        except (OSError, ValueError) as error:
            log(f"starting without the earlier state: {error}")

    def save(self):
        try:
            self.cfg.state_file.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile("w", dir=self.cfg.state_file.parent, delete=False) as file:
                json.dump(self.state, file)
            os.replace(file.name, self.cfg.state_file)
        except OSError as error:
            log(f"cannot save the state: {error}")

    def tell(self, text):
        log(text)
        self.state["unsent"] = [*self.state["unsent"], text][-20:]

    def tell_once(self, name, trouble, text):
        if self.state["told"].get(name) != trouble:
            self.state["told"][name] = trouble
            self.tell(text)

    def fine(self, name):
        self.state["failures"].pop(name, None)
        if self.state["told"].pop(name, None):
            self.tell(f"{name}: fine again")

    def tick(self):
        now = self.now()
        # The timer fires each minute; half of one is its jitter.
        if not self.cfg.interval_secs or 0 <= now - self.state["last_run"] < self.cfg.interval_secs - 30:
            return
        self.state["last_run"] = now
        try:
            with try_lock(self.cfg.server_lock) as held:
                busy = self.open_operation() if held else "another tool is changing the server"
                if busy:
                    log(f"standing aside: {busy}")
                    self.state["failures"] = {}
                else:
                    self.make_room()
                    self.check()
        finally:
            unsent = self.state["unsent"]
            if unsent and self.send(self.cfg.webhook_file, "\n".join([f"AQ watchdog on {socket.gethostname()}", *unsent])):
                self.state["unsent"] = []
            self.save()

    def open_operation(self):
        """The host-control operation that waits or runs, from the spool."""
        spool, now = self.cfg.spool_dir, self.now() * 1000

        def expired(path):
            try:
                return json.loads(path.read_text())["expires_at_ms"] < now
            except (OSError, ValueError, KeyError, TypeError):
                return False
        # Host control does not start an expired request.
        waiting = {n for n in names(spool / "requests") if not expired(spool / "requests" / n)}
        claimed = names(spool / "claimed") - names(spool / "receipts")
        for name in claimed:
            if expired(spool / "claimed" / name):
                self.tell_once("operation", name, f"host-control operation {name.removesuffix('.json')} is past its "
                               "deadline and still open; nothing is restarted until host control ends it")
        if not claimed:
            self.state["told"].pop("operation", None)
        return f"host-control operation {min(claimed | waiting)} is open" if claimed | waiting else None

    def make_room(self):
        floor = self.cfg.min_free_gib
        before = self.free()
        if not floor or before >= floor:
            return self.fine("disk")
        why, done = f"disk: {before:.1f} GiB free, under {floor}", []
        # The newest dumps stay: the last one is a rollback. 0 keeps them all.
        dumps = sorted((int(m[1]), entry) for entry in self.cfg.backups_dir.iterdir()
                       if (m := DUMP.fullmatch(entry.name)) and entry.is_file() and not entry.is_symlink())
        for _, dump in dumps[:-self.cfg.keep_dumps] if self.cfg.keep_dumps else []:
            if self.free() >= floor:
                break
            try:
                dump.unlink()
            except OSError as error:
                log(f"cannot remove {dump.name}: {error}")
                continue
            log(f"{why}: removed {dump.name}")
            done.append(dump.name)
        for argv in self.cfg.free_commands:
            if self.free() >= floor:
                break
            code, output = self.run(argv)
            log(f"{why}: ran {argv}: exit {code}: {output}")
            done.append(argv[0])
        after = self.free()
        text = f"{why}; cleaned up {', '.join(done) or 'nothing'}; now {after:.1f} GiB"
        if after >= floor:
            self.state["told"].pop("disk", None)
            self.tell(text)
        else:
            self.tell_once("disk", "short", f"{text}. This needs you: agents do not start on a short disk")

    def database(self):
        code, output = self.run(self.cfg.database_probe)
        return None if code == 0 else f"the probe ended with {code}: {output}", code != STARTING

    def server(self):
        return self.ready(self.cfg.ready_url), True

    def events(self):
        if not self.cfg.max_event_lag_secs:
            return None, True
        code, output = self.run(self.cfg.event_lag)
        try:
            lag = float(output) if code == 0 else None
        except ValueError:
            lag = None
        if lag is None:
            log(f"events: cannot read the lag: exit {code}: {output}")  # says nothing about progress
        elif lag > self.cfg.max_event_lag_secs:
            return f"the oldest event has waited {lag:.0f} s", True
        return None, True

    def check(self):
        # Each needs the one before it, so only the first failure is acted on.
        for name, probe, restart in (("database", self.database, self.cfg.database_restart),
                                     ("server", self.server, self.cfg.server_restart),
                                     ("events", self.events, self.cfg.server_restart)):
            why, may_restart = probe()
            if why:
                return self.failed(name, why, may_restart, restart)
            self.fine(name)

    def failed(self, name, why, may_restart, restart):
        cfg, now = self.cfg, self.now()
        count = self.state["failures"][name] = self.state["failures"].get(name, 0) + 1
        why = f"{name}: {why}"
        log(f"{why} ({count} in a row)")
        if not cfg.failures_before_restart:
            return self.tell_once(name, "off", f"{why}. Restarts are switched off")
        if count < cfg.failures_before_restart:
            return
        if not may_restart:
            return self.tell_once(name, "starting", f"{why}. It is still starting, so it is left alone")
        if name == "events" and name in self.state["told"]:
            return self.tell_once(name, "stuck", f"{why}. A restart did not help; this needs you")
        # Events and readiness restart the same server, so they share its bound.
        target = "database" if name == "database" else "server"
        recent = [t for t in self.state["restarts"].get(target, []) if now - t < cfg.restart_window_secs]
        if cfg.max_restarts and len(recent) >= cfg.max_restarts:
            return self.tell_once(name, "bound", f"{why}. Restarted {len(recent)} times in {cfg.restart_window_secs} s "
                                  "without success; this needs you")
        self.state["restarts"][target] = [*recent, now]
        self.state["failures"][name] = 0
        self.state["told"][name] = "restarted"
        self.save()  # before the restart: a run cut short still counts it
        log(f"{why}: restarting: {restart}")
        code, output = self.run(restart)
        self.tell(f"{why}. " + ("Restarted" if code == 0 else f"The restart failed with {code}: {output}"))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        cfg = load_config(args.config)
    except (OSError, ValueError, TypeError) as error:
        parser.exit(2, f"{args.config}: {error}\n")
    if not args.check:
        Watchdog(cfg).tick()


if __name__ == "__main__":
    main()
