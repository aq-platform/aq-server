#!/usr/bin/env python3
"""Two-worker recovery test (X7): checkpoint on worker one, resume on worker two.

Each case drives a backend through public interfaces only and asserts on what
the server and the two isolated worker stores report:

  checkpoint-handoff        save a managed checkpoint on worker one, disconnect
                            worker one and the upstream remote, restart the
                            server, resume on worker two with the same edits,
                            one settlement and the dependent picked up
  interrupted-publication   interrupt protected delivery after the push and
                            before settlement; reconciliation settles once and
                            unblocks the dependent
  wrong-grant               a grant for another attempt or revision is refused
                            with diagnostic evidence and no extra attempt
  revoked-grant             a revoked grant cannot launch; no extra attempt
  failed-handoff            worker two cannot hydrate the candidate; the task
                            records a diagnostic and spends no extra attempt

`--list` prints the cases. CI runs every required case (`--require-all`); a
missing fixture, an empty or partial selection, a case without assertions or a
failed teardown fails the run. Evidence (release identities, outcomes,
sanitized timelines, transfer counts, measured storage, memory and timing, and
the reproducing command) is written to $AQ_HANDOFF_EVIDENCE_DIR or a printed
temporary directory.

The image backend needs a packaged native runtime that can execute run-native
attempts with a deterministic agent (see `IMAGE_FIXTURES`). The product build
does not ship one yet, so the image backend refuses in preflight and names
what is missing. The mocked driver tests (scripts/test-handoff-smoke.py) run
the same cases against a recorded in-memory backend.
"""
import argparse
import os
from pathlib import Path
import shutil
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import handoff_scenarios as hs  # noqa: E402

DIGEST_PINNED = r"[a-z0-9][a-z0-9./:_-]*@sha256:[0-9a-f]{64}"


# Cases --------------------------------------------------------------------

def checkpoint_handoff(ctx):
    b = ctx.backend
    repo = b.repository("plain")
    first, second = b.worker("worker-one"), b.worker("worker-two")
    ctx.check(b.store(first) != b.store(second), "worker stores must be distinct")
    ctx.check(first["node_id"] != second["node_id"], "worker identities must be distinct")
    parent = b.task(repo, title="Plain parent change")
    dependent = b.task(repo, title="Dependent of the plain parent", blocked_by=parent)
    b.start(first)
    ctx.defer("stop worker-one", lambda: b.stop(first))
    attempt = b.wait_running(parent, first)
    ctx.event("running", task=parent, attempt=attempt["attempt_id"], node=first["node_id"])
    ctx.equal(b.eligible(dependent), False, "dependent is not eligible before its blocker settles")
    with hs.measured(ctx, "checkpoint"):
        candidate = b.checkpoint(attempt, repo.facts["edit"])
    ctx.event("checkpoint", candidate=candidate["oid"], operation_id=candidate["operation_id"])
    ctx.check(len(candidate["oid"]) == 40, "checkpoint names a commit")
    b.disconnect(first)
    b.disconnect_upstream()
    ctx.defer("reconnect upstream", b.reconnect_upstream)
    with hs.measured(ctx, "server_restart"):
        b.restart_server()
    ctx.event("server_restarted")
    b.reconnect_upstream()
    b.start(second)
    ctx.defer("stop worker-two", lambda: b.stop(second))
    successor = b.wait_running(parent, second)
    ctx.event("resumed", attempt=successor["attempt_id"], node=second["node_id"], base=successor["base"])
    ctx.check(successor["attempt_id"] != attempt["attempt_id"], "the successor is a new attempt")
    ctx.equal(successor["base"], candidate["oid"], "worker two starts from the checkpoint")
    ctx.equal(b.workspace_digest(successor, repo.facts["edit"]), repo.facts["edit_digest"],
              "worker two sees the same edits")
    ctx.equal(b.operation(successor, candidate["operation_id"]), candidate["oid"],
              "the retained operation identity resolves to the same commit")
    b.finish(successor)
    b.reconcile(parent)
    settlements = b.settlements(parent)
    ctx.equal(len(settlements), 1, "one settlement after a repeated reconciliation")
    ctx.equal(b.attempts(parent), [attempt["attempt_id"], successor["attempt_id"]], "no duplicate attempt")
    picked = b.wait_running(dependent, second)
    ctx.event("dependent_picked_up", attempt=picked["attempt_id"])
    ctx.equal(picked["base"], settlements[0]["oid"], "the dependent starts from the settled result")
    record_costs(ctx, b, parent, (first, second))


def interrupted_publication(ctx):
    b = ctx.backend
    repo = b.repository("plain")
    worker = b.worker("worker-one")
    parent = b.task(repo, title="Interrupted publication")
    dependent = b.task(repo, title="Dependent of the interrupted publication", blocked_by=parent)
    b.start(worker)
    ctx.defer("stop worker-one", lambda: b.stop(worker))
    attempt = b.wait_running(parent, worker)
    b.checkpoint(attempt, repo.facts["edit"])
    b.interrupt_publication(attempt)
    ctx.event("publication_interrupted", attempt=attempt["attempt_id"])
    b.finish(attempt)
    ctx.equal(b.settlements(parent), [], "no settlement while publication is interrupted")
    b.restart_server()
    b.resume_publication(attempt)
    ctx.event("publication_resumed")
    settlements = b.settlements(parent)
    ctx.equal(len(settlements), 1, "reconciliation settles once")
    b.reconcile(parent)
    ctx.equal(len(b.settlements(parent)), 1, "a repeated reconciliation adds no settlement")
    ctx.equal(b.attempts(parent), [attempt["attempt_id"]], "no duplicate attempt")
    picked = b.wait_running(dependent, worker)
    ctx.equal(picked["base"], settlements[0]["oid"], "the dependent starts from the published result")
    record_costs(ctx, b, parent, (worker,))


def refused_grant(kind):
    def case(ctx):
        b = ctx.backend
        repo = b.repository("plain")
        first, second = b.worker("worker-one"), b.worker("worker-two")
        task = b.task(repo, title=f"{kind} grant")
        b.start(first)
        ctx.defer("stop worker-one", lambda: b.stop(first))
        attempt = b.wait_running(task, first)
        grant = b.grant(attempt)
        altered = hs.wrong_grant(grant) if kind == "wrong" else hs.revoked_grant(grant, b.now_ms())
        if kind == "revoked":
            b.revoke(attempt)
        refusal = b.deliver_grant(second, altered)
        ctx.event("grant_refused", kind=kind, code=refusal.get("code"))
        ctx.check(refusal.get("launched") is False, "the altered grant launches nothing")
        ctx.check(bool(refusal.get("code")) and bool(refusal.get("diagnostic")), "the refusal is diagnosable")
        ctx.equal(b.attempts(task), [attempt["attempt_id"]], "no duplicate attempt")
    case.__name__ = kind + "_grant"
    return case


def failed_handoff(ctx):
    b = ctx.backend
    repo = b.repository("plain")
    first, second = b.worker("worker-one"), b.worker("worker-two")
    task = b.task(repo, title="Failed handoff")
    b.start(first)
    ctx.defer("stop worker-one", lambda: b.stop(first))
    attempt = b.wait_running(task, first)
    candidate = b.checkpoint(attempt, repo.facts["edit"])
    b.disconnect(first)
    b.withhold_candidate(candidate)
    ctx.defer("restore candidate", lambda: b.restore_candidate(candidate))
    b.start(second)
    ctx.defer("stop worker-two", lambda: b.stop(second))
    diagnostic = b.wait_hold(task)
    ctx.event("handoff_held", reason=diagnostic.get("reason"))
    for key in ("reason", "responsible", "next_action", "last_change"):
        ctx.check(bool(diagnostic.get(key)), f"the hold names its {key}")
    ctx.equal(b.attempts(task), [attempt["attempt_id"]], "a failed handoff spends no extra attempt")
    b.restore_candidate(candidate)
    successor = b.wait_running(task, second)
    ctx.equal(successor["base"], candidate["oid"], "recovery resumes the same candidate")
    ctx.equal(len(b.attempts(task)), 2, "exactly one successor after recovery")


def record_costs(ctx, backend, task, workers):
    ctx.measure("transfers", backend.transfers(task))
    ctx.measure("receipts", backend.receipts(task))
    for worker in workers:
        ctx.measure(worker["name"] + "_store_bytes", backend.store_bytes(worker))
        ctx.measure(worker["name"] + "_peak_memory_bytes", backend.peak_memory(worker))


CASES = [
    hs.Case("checkpoint-handoff", checkpoint_handoff, fixtures=("git", "plain-parent"),
            description="managed checkpoint, disconnect, server restart, resume on worker two"),
    hs.Case("interrupted-publication", interrupted_publication, fixtures=("git", "plain-parent"),
            description="interrupted protected delivery settles once and unblocks a dependent"),
    hs.Case("wrong-grant", refused_grant("wrong"), fixtures=("git", "plain-parent")),
    hs.Case("revoked-grant", refused_grant("revoked"), fixtures=("git", "plain-parent")),
    hs.Case("failed-handoff", failed_handoff, fixtures=("git", "plain-parent")),
]


# Fixtures -----------------------------------------------------------------

def common_fixtures():
    return {
        "git": hs.Fixture("git", lambda: None if shutil.which("git") else "git is not on PATH"),
        "plain-parent": hs.Fixture("plain-parent", lambda: None),
    }


def image_fixtures(env):
    """What the image backend needs before it creates anything."""
    import re

    def pinned(variable, what):
        def check():
            value = env.get(variable, "")
            if not value:
                return f"set {variable} to the digest-pinned {what}"
            if not re.fullmatch(DIGEST_PINNED, value):
                return f"{variable} must be digest-pinned"
            return None
        return check

    def tool(name):
        return lambda: None if shutil.which(name) else f"{name} is not on PATH"

    def sandbox():
        path = env.get("AQ_HANDOFF_SANDBOX_SOCKET", "/run/aq-sandbox/podman.sock")
        return None if os.path.exists(path) else f"no dedicated sandbox daemon socket at {path} (scripts/ci-sandbox-socket)"

    return {
        "docker": hs.Fixture("docker", tool("docker")),
        "sandbox-socket": hs.Fixture("sandbox-socket", sandbox),
        # A runtime that executes `aq-worker run-native` with a deterministic
        # agent: worker, session host, agent client, tmux and the harness
        # executable built from the vendored worker candidate.
        "native-runtime-image": hs.Fixture("native-runtime-image",
                                           pinned("AQ_HANDOFF_NATIVE_RUNTIME_IMAGE", "packaged native worker runtime")),
        "sandbox-template-image": hs.Fixture("sandbox-template-image",
                                             pinned("AQ_HANDOFF_TEMPLATE_IMAGE", "admitted sandbox template")),
    }


IMAGE_FIXTURE_NAMES = ("docker", "sandbox-socket", "native-runtime-image", "sandbox-template-image")


class ImageBackend:
    """Disposable PostgreSQL, Graph, aq-git and server images with two run-native workers.

    Preflight names every missing prerequisite. The product build does not
    package a native runtime yet, so setup refuses rather than substituting the
    legacy run-execution harness, which cannot validate this path."""
    kind = "images"

    def setup(self, defer):
        raise hs.ScenarioError("the image backend requires a packaged native runtime; "
                               "the product build provides none (see scripts/handoff-smoke.py)")

    def identities(self):
        return {}

    def diagnostics(self, case):
        return {}


def main(argv=None, backend=None, fixtures=None, cases=None):
    argv = sys.argv if argv is None else argv
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--case", action="append", default=[], help="run only this case (repeatable)")
    parser.add_argument("--list", action="store_true", help="print the registered cases")
    parser.add_argument("--require-all", action="store_true", help="fail unless every required case is selected (CI)")
    parser.add_argument("--evidence-dir", type=Path, default=os.environ.get("AQ_HANDOFF_EVIDENCE_DIR"))
    args = parser.parse_args(argv[1:])
    cases = CASES if cases is None else cases
    if args.list:
        for case in cases:
            print(case.name + ("" if case.required else " (optional)"))
        return 0
    if backend is None:
        backend = ImageBackend()
        registered = {**common_fixtures(), **image_fixtures(os.environ)}
        cases = [hs.Case(c.name, c.run, c.required, (*IMAGE_FIXTURE_NAMES, *c.fixtures), c.description) for c in cases]
    else:
        registered = fixtures if fixtures is not None else common_fixtures()
    evidence = args.evidence_dir or Path(tempfile.mkdtemp(prefix="aq-handoff-evidence-"))
    runner = hs.Runner(cases, registered, backend, evidence, require_all=args.require_all, argv=argv)
    status = runner.run(args.case)
    record = runner.record
    print(f"handoff: {record['outcome']}" + (f": {record['error']}" if record.get("error") else ""),
          file=sys.stderr if status else sys.stdout)
    print(f"handoff: evidence {evidence}", flush=True)
    return status


if __name__ == "__main__":
    sys.exit(main())
