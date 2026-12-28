#!/usr/bin/env python3
"""Apply one persisted AQ rollout step through the installed worker deployer."""
import argparse
import fcntl
import importlib.util
import os
import re
import subprocess
import sys
import uuid
from pathlib import Path


def load_deployer(path):
    spec = importlib.util.spec_from_file_location("worker_deployer", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def installer(worker, deployer, state, revision):
    # Resolve and extract by immutable image ID using the worker deployer's
    # publication path. This also checks the binary's reported version.
    path, slash, name = deployer.cfg.image.split("@", 1)[0].rpartition("/")
    ref = f"{path}{slash}{name.split(':', 1)[0]}:sha-{revision}"
    info = deployer.resolve(state, ref)
    if (info["Config"]["Labels"] or {}).get(worker.REVISION) != revision:
        raise worker.Failure(f"{ref} did not resolve to revision {revision}")
    entry = deployer.publish(state, revision, info)
    if entry["qualified_image"]["id"] != info["Id"]:
        raise worker.Failure(f"{ref} disagrees with its retained published image")
    return entry


def update(worker, deployer, machine_id, receiver, revision, previous):
    state = deployer.load()
    waiting = deployer.reconcile_windows(state)
    if waiting or deployer.active_reservation(state):
        raise worker.Deferred("the installed worker deployer is still reconciling a maintenance window")
    machine, _ = deployer.machine(machine_id)
    if receiver not in {node["node"]["id"] for node in machine["nodes"]}:
        raise worker.Failure(f"{receiver} does not belong to {machine_id}")
    if (machine.get("control") or {}).get("desired") not in ("running", "draining"):
        raise worker.Deferred(f"{machine_id}: machine is not available for a receiver update")
    if receiver not in deployer.fresh_receivers(deployer.host.diagnostics()):
        raise worker.Deferred(f"{machine_id}: update receiver is offline")
    if deployer.runs(machine, "+" + revision):
        if all(node["health"] == "online" for node in machine["nodes"]):
            return
        raise worker.Deferred(f"{machine_id}: waiting for every worker node to report")
    if not deployer.runs(machine, "+" + previous):
        raise worker.Failure(f"{machine_id}: worker revision changed outside this rollout")
    if machine_id in state["held"]:
        raise worker.Failure(f"{machine_id}: the worker deployer retained a failed rollback")
    existing = state.get("deployments", {}).get(machine_id)
    if existing and existing.get("status") not in worker.FINISHED and existing["revision"] != revision:
        raise worker.Deferred(f"{machine_id}: waiting for the previous receiver update to settle")
    # The gateway's install manifest is fleet-wide. Use the actual prior
    # revision observed on this machine as the compensating installer.
    target = installer(worker, deployer, state, revision)
    original = installer(worker, deployer, state, previous)
    entry = {**target, "previous": original}
    deployer.update_machine(state, machine, receiver, entry)
    result = state["deployments"][machine_id]
    if result.get("update_error"):
        raise worker.Failure(deployer.update_failure(result))
    final, _ = deployer.machine(machine_id)
    if not deployer.runs(final, "+" + revision) or not all(node["health"] == "online" for node in final["nodes"]):
        raise worker.Deferred(f"{machine_id}: waiting for the updated worker")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--deployer", required=True, type=Path)
    parser.add_argument("--config", type=Path)
    args = parser.parse_args()
    operation = uuid.UUID(os.environ["AQ_HOST_OPERATION_ID"])
    machine = os.environ["AQ_HOST_WORKER_MACHINE"]
    receiver = str(uuid.UUID(os.environ["AQ_HOST_WORKER_NODE"]))
    revision = os.environ["AQ_HOST_COMMIT"]
    previous = os.environ["AQ_HOST_PREVIOUS_COMMIT"]
    expires = int(os.environ["AQ_HOST_OPERATION_EXPIRES_AT_MS"])
    if not all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in (revision, previous)):
        parser.error("the target and previous worker commits must be full revisions")
    worker = load_deployer(args.deployer.resolve(strict=True))
    config = worker.Config.load(args.config or worker.DEFAULT_CONFIG)
    os.umask(0o077)
    config.state_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    host = worker.Host(config)
    deployer = worker.Deployer(config, host)
    while host.wall() * 1000 < expires:
        with (config.state_dir / "lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                update(worker, deployer, machine, receiver, revision, previous)
                return 0
            except (BlockingIOError, worker.Deferred) as error:
                worker.log(f"{operation}: {error}")
            except (worker.Failure, subprocess.SubprocessError) as error:
                worker.log(f"{operation}: {error}")
                return 1
        host.sleep(config.poll_secs)
    worker.log(f"{operation}: worker update deadline expired")
    return 1


if __name__ == "__main__":
    sys.exit(main())
