#!/usr/bin/python3
"""Deterministic Claude-shaped program for the two-worker recovery test (X7).

CI only: the `handoff-template` stage of Dockerfile.worker installs it as
/opt/aq/bin/claude. It speaks the same sandbox protocol as the X7a fixture
(`tools/qualification/managed_checkpoint_agent.py` of the pinned worker): it
records checkpoints through the attempt-scoped channel and reports its
conclusion through the Stop hook in ~/settings.json. Unlike that fixture it
knows which attempt of the recovery run it is, from the workspace it finds:

  first      no notes/checkpoint.txt: make the parent edit, record a
             checkpoint, write the observation file and wait without ever
             concluding. Only a graceful stop of the node (a handoff) ends it.
  successor  the edit is present and resumed.txt is not: verify the edit
             byte for byte, write resumed.txt naming what it found, record a
             checkpoint and conclude.
  dependent  resumed.txt is present: write dependent.txt, record a checkpoint
             and conclude.

Every phase writes /tmp/aq-handoff-fixture.json inside the sandbox (phase,
checkpoint commit, observed digests) so the driver can read it with an exec
through the sandbox daemon. The edit is fixed here and in
scripts/handoff_scenarios.py (PLAIN_EDIT); the driver tests keep them equal.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

VERSION = "2.1.357 (deterministic AQ handoff fixture)"
CHANNEL = "unix:/aq/channel/aq.sock"
ROUTE = "/v1/agent/workspace/commits"
OBSERVATION = Path("/tmp/aq-handoff-fixture.json")
EDIT = {"value.txt": "green\n", "notes/checkpoint.txt": "edited before the managed checkpoint\n"}
MARKER = "notes/checkpoint.txt"
RESUMED = "resumed.txt"
DEPENDENT = "dependent.txt"


def digest(files):
    """The same canonical digest as handoff_scenarios.tree_digest."""
    body = {name: hashlib.sha256(data.encode()).hexdigest() for name, data in sorted(files.items())}
    return hashlib.sha256(json.dumps(body, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def record(socket, message):
    reply = subprocess.run(
        ["curl", "--disable", "--silent", "--show-error", "--max-time", "60", "--noproxy", "*",
         "--request", "POST", "--unix-socket", socket, "--header", "Content-Type: application/json",
         "--data-binary", json.dumps({"message": message}), "--write-out", "\n%{http_code}", "http://aq" + ROUTE],
        check=True, capture_output=True)
    body, status = reply.stdout.rsplit(b"\n", 1)
    if not 200 <= int(status) < 300:
        raise ValueError("checkpoint response was not successful")
    commit = json.loads(body)["commit"]
    if isinstance(commit, dict) and commit.get("algorithm") == "sha1":
        commit = commit["hex"]
    if not isinstance(commit, str) or not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("checkpoint response did not identify a SHA-1 commit")
    return commit


def observe(phase, **fields):
    OBSERVATION.write_text(json.dumps({"schema_version": 1, "phase": phase, **fields}, sort_keys=True) + "\n")


def found(work):
    return {name: (work / name).read_text() if (work / name).is_file() else None for name in EDIT}


def first(socket, work):
    for name, data in EDIT.items():
        (work / name).parent.mkdir(parents=True, exist_ok=True)
        (work / name).write_text(data)
    commit = record(socket, "Handoff fixture: parent edit")
    observe("first", checkpoint=commit, edit_digest=digest(EDIT))
    # Never conclude: the node's graceful stop hands this attempt off.
    while True:
        time.sleep(10)


def successor(socket, work):
    seen = found(work)
    if seen != EDIT:
        observe("successor", error="the saved edit is missing or changed", found=seen)
        raise RuntimeError("the successor did not start from the saved edit")
    (work / RESUMED).write_text(f"resumed from edit {digest(EDIT)}\n")
    commit = record(socket, "Handoff fixture: resume")
    observe("successor", checkpoint=commit, edit_digest=digest(seen))
    return f"Outcome: done\nChanges: {RESUMED}\nResumed from the saved edit {digest(seen)}; checkpoint {commit}"


def dependent(socket, work):
    seen = found(work)
    (work / DEPENDENT).write_text("dependent of the resumed parent\n")
    commit = record(socket, "Handoff fixture: dependent")
    observe("dependent", checkpoint=commit, edit_digest=digest(seen) if None not in seen.values() else None,
            resumed=(work / RESUMED).read_text())
    return f"Outcome: done\nChanges: {DEPENDENT}\nDependent started from the settled parent; checkpoint {commit}"


def child_pin(socket, work, pins):
    """Build against the read-only children, then hand off or conclude (see child_pin_fixture)."""
    document = json.loads((work / pins.MANIFEST).read_text())
    successor = (work / pins.PARENT_EDIT).exists()
    phase = "child-successor" if successor else "child-first"
    try:
        report = (pins.resume if successor else pins.build)(work, document)
    except (OSError, ValueError, KeyError) as error:
        observe(phase, error=str(error)[:500])
        raise
    commit = record(socket, "Child pin fixture: " + ("resumed build" if successor else "parent build"))
    observe(phase, checkpoint=commit, digest=report["digest"], mode=document["mode"],
            children=[{key: child[key] for key in ("path", "label", "refusals")} for child in report["children"]])
    if document["mode"] == "handoff":
        # Only the owner's stop of this node ends the attempt, so the driver can
        # inspect the running sandbox's mounts and grants first.
        while True:
            time.sleep(10)
    conclude(f"Outcome: done\nChanges: {pins.OUTPUT}, {pins.PARENT_EDIT}\n"
             f"Built against {len(report['children'])} read-only children ({report['digest']}); checkpoint {commit}")


def conclude(conclusion):
    settings = json.loads((Path.home() / "settings.json").read_text())
    hook = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
    subprocess.run(["/bin/bash", "-c", hook], check=True, text=True,
                   input=json.dumps({"hook_event_name": "Stop", "last_assistant_message": conclusion}))
    # As with the interactive harness, the worker stops the container after seeing the hook.
    while True:
        time.sleep(10)


def rollout_probe(socket, work, spec):
    read = inventory(work, spec)
    (work / "rollout-result.txt").write_text("Verified rollout workspace.\n")
    commit = record(socket, "Verify the rollout workspace")
    observe("rollout", files=read, checkpoint=commit)
    while not Path("/tmp/aq-rollout-finish").exists():
        time.sleep(1)
    conclude("Outcome: done\nChanges: rollout-result.txt")


def inventory(work, spec):
    return {path: hashlib.sha256((work / path).read_bytes()).hexdigest()
            for path in json.loads(spec.read_text())}


def main():
    if sys.argv[1:] == ["--version"]:
        print(VERSION)
        return
    work = Path.cwd()
    if work != Path("/aq/work") or os.environ.get("AQ_CHANNEL") != CHANNEL:
        raise RuntimeError("expected the attempt-scoped sandbox channel")
    socket = CHANNEL.removeprefix("unix:")
    # The direct-child sibling (scripts/child-pin-smoke.py) marks its parent
    # base with the child manifest. X7's plain protocol is unchanged.
    import child_pin_fixture as pins
    if (work / pins.MANIFEST).exists():
        child_pin(socket, work, pins)
    probe = work / "notes/rollout-probe.json"
    if probe.is_file():
        rollout_probe(socket, work, probe)
    # A sibling CI case starts with this marker and a plain, asset-free base.
    # Leave X7's plain handoff protocol unchanged.
    from lfs_custody_fixture import (MARKER as LFS_MARKER, PATH as LFS_PATH, PUBLICATION_MARKER, facts, history,
                                     publication, versions)
    if (work / PUBLICATION_MARKER).exists():
        publication(work, lambda message: record(socket, message), observe, conclude)
    if (work / LFS_MARKER).exists():
        pins = work / "notes/rollout-pins.json"
        children = {"children": inventory(work, pins)} if pins.is_file() else {}
        if (work / LFS_PATH).exists():
            expected = facts(versions()[0])
            actual = facts((work / LFS_PATH).read_bytes())
            if actual != expected:
                raise RuntimeError("cold worker did not materialize the retained asset")
            observe("lfs-successor", materialized=actual, **children)
        else:
            saved = history(work, lambda message: record(socket, message))
            observe("lfs-first", **saved, **children)
        while True:
            time.sleep(10)
    if not (work / MARKER).exists():
        first(socket, work)
    elif not (work / RESUMED).exists():
        conclude(successor(socket, work))
    else:
        conclude(dependent(socket, work))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"handoff fixture agent failed: {type(error).__name__}")
