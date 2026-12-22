#!/usr/bin/env python3
"""Two-worker recovery test (X7): graceful stop on worker one, resume on worker two.

Each case drives a backend through supported product interfaces only and
asserts on what the server and the two isolated worker stores report:

  checkpoint-handoff        worker one's attempt saves a checkpoint; its node
                            service stops gracefully, which records a handoff
                            (an attempt_handoffs row) and the attempt's result;
                            worker two continues from the candidate that
                            successor_base builds from that result, with the
                            same edits; one settlement, then the dependent is
                            picked up
  interrupted-publication   the disposable upstream refuses pushes during
                            protected delivery; after it is restored the
                            existing result.publication.reconcile command
                            settles exactly once and unblocks the dependent
  wrong-grant               GET /v1/git/grants/{attempt} with another node's
                            credential, or for another attempt, is refused
                            with diagnostic evidence and no extra attempt
  revoked-grant             the same request after the node is revoked is
                            refused; no extra attempt
  failed-handoff            the successor's candidate cannot be built (central
                            aq-git unavailable): the task is held with the X7b
                            reason handoff_candidate_not_ready, no attempt
                            starts from the original base, and once aq-git is
                            back exactly one successor starts from the
                            candidate

Out of scope (owner decision c2c9edf8, option c1): a successor after a node
disconnects and the revoke-driven resume of its edits, aq-worker checkpoint
salvage, and any new publication-interrupt API. No case uses a server fault
hook; there is none.

`--list` prints the cases. Without `--case` the run selects every required
case; `interrupted-publication` is optional: it is a known product gap, split
out of X7 by the owner (see BLOCKED_PUBLICATION in scripts/handoff_stack.py). `--require-all`
refuses a selection that skips a required case. Missing fixtures, an empty selection, a case without assertions
and failed teardown all fail the run. Evidence (release identities, outcomes,
sanitized timelines, transfer counts, measured storage, memory and timing, and
the reproducing command) is written to $AQ_HANDOFF_EVIDENCE_DIR or a printed
temporary directory.

The image backend (scripts/handoff_stack.py) builds the X7a native runtime and
a successor-aware template, then runs a disposable stack with two run-native
service nodes. The mocked driver tests (scripts/test-handoff-smoke.py) run the
same cases against a recorded in-memory backend; they are not image results.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import handoff_scenarios as hs  # noqa: E402

HANDOFF_REASON = "owner_stop"
# With central aq-git down the server holds the successor before its candidate step, at initial
# composition (owner decision, X7e): the successor is held and nothing starts from the original base.
# The X7b refusal (handoff_candidate_not_ready) is accepted too, when it names its reason.
AQ_GIT_DOWN_HOLD = ("source_observation", "git_service_unavailable")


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
    ctx.event("running", task=parent, attempt=attempt["attempt_id"], node=first["node_id"], base=attempt["base"])
    ctx.equal(attempt["base"], repo.commits["base"], "worker one starts from the fixture base")
    ctx.equal(b.eligible(dependent), False, "dependent is not eligible before its blocker settles")
    with hs.measured(ctx, "checkpoint"):
        saved = b.checkpoint(attempt, repo.facts["edit"])
    ctx.event("checkpoint", commit=saved["oid"])
    ctx.check(len(saved["oid"]) == 40, "the checkpoint names a commit")
    with hs.measured(ctx, "graceful_stop"):
        handoff = b.graceful_stop(first, attempt)
    ctx.event("handed_off", attempt=attempt["attempt_id"], reason=handoff.get("reason"),
              report=handoff.get("report_id"), retained_checkpoint=handoff.get("checkpoint_oid"))
    ctx.equal(handoff.get("reason"), HANDOFF_REASON, "the owner's stop records an owner-stop handoff")
    ctx.equal(handoff.get("node_id"), first["node_id"], "the handoff belongs to worker one")
    # The node's result commit (the handoff's work and note) is built on the agent's checkpoint.
    ctx.check(b.descends(handoff.get("checkpoint_oid"), saved["oid"]),
              "the predecessor's retained result builds on the saved checkpoint")
    with hs.measured(ctx, "reader_restart"):
        b.restart_readers()
    ctx.equal(b.handoff(attempt).get("checkpoint_oid"), handoff.get("checkpoint_oid"),
              "reader restart preserves the handoff checkpoint")
    b.start(second)
    ctx.defer("stop worker-two", lambda: b.stop(second))
    with hs.measured(ctx, "successor_pickup"):
        successor = b.wait_running(parent, second)
    row = b.handoff(attempt)
    ctx.event("resumed", attempt=successor["attempt_id"], node=second["node_id"], base=successor["base"],
              candidate=row.get("candidate_oid"))
    ctx.check(successor["attempt_id"] != attempt["attempt_id"], "the successor is a new attempt")
    ctx.check(bool(row.get("candidate_oid")), "successor_base recorded the handoff candidate")
    ctx.check(row.get("candidate_oid") != attempt["base"], "the candidate is not the original base")
    ctx.equal(successor["base"], row.get("candidate_oid"), "worker two starts from the successor candidate")
    ctx.equal(b.workspace_digest(successor, repo.facts["edit"]), repo.facts["edit_digest"],
              "worker two sees the saved edits")
    b.finish(successor)
    settlements = b.settlements(parent)
    ctx.equal(len(settlements), 1, "one settlement")
    ctx.equal(settlements[0]["attempt_id"], successor["attempt_id"], "the successor owns the settlement")
    picked = b.wait_running(dependent, second)
    ctx.event("dependent_picked_up", attempt=picked["attempt_id"], node=second["node_id"],
              base=picked["base"], settlement=settlements[0]["oid"])
    ctx.equal(picked["base"], settlements[0]["oid"], "the dependent starts from the settled result")
    b.finish(picked)
    ctx.equal(b.settlements(parent), settlements, "the parent settlement remains unique after the dependent runs")
    ctx.equal(b.attempts(parent), [attempt["attempt_id"], successor["attempt_id"]], "no duplicate attempt")
    record_costs(ctx, b, parent, (first, second))


def interrupted_publication(ctx):
    b = ctx.backend
    repo = b.repository("settled")
    worker = b.worker("worker-two")
    parent = b.task(repo, title="Interrupted publication")
    dependent = b.task(repo, title="Dependent of the interrupted publication", blocked_by=parent)
    b.block_upstream()
    ctx.defer("restore upstream", b.restore_upstream)
    b.start(worker)
    ctx.defer("stop worker-two", lambda: b.stop(worker))
    attempt = b.wait_running(parent, worker)
    b.finish(attempt, published=False)
    ctx.event("publication_blocked", attempt=attempt["attempt_id"])
    ctx.equal(b.settlements(parent), [], "no settlement while the upstream refuses pushes")
    ctx.equal(b.eligible(dependent), False, "the dependent waits for the interrupted publication")
    b.restore_upstream()
    b.reconcile_publication(attempt)
    ctx.event("publication_reconciled")
    settlements = b.settlements(parent)
    ctx.equal(len(settlements), 1, "reconciliation settles exactly once")
    b.reconcile_publication(attempt)
    ctx.equal(len(b.settlements(parent)), 1, "a repeated reconciliation adds no settlement")
    ctx.equal(b.attempts(parent), [attempt["attempt_id"]], "no duplicate attempt")
    picked = b.wait_running(dependent, worker)
    ctx.equal(picked["base"], settlements[0]["oid"], "the dependent starts from the published result")
    b.finish(picked)
    record_costs(ctx, b, parent, (worker,))


def refused_grant(kind):
    def case(ctx):
        b = ctx.backend
        repo = b.repository("held")
        # The revoked node is never used again; later cases keep worker one.
        first = b.worker("worker-one" if kind == "wrong" else "worker-revoked")
        second = b.worker("worker-two")
        task = b.task(repo, title=f"{kind} grant")
        b.start(first)
        ctx.defer("stop " + first["name"], lambda: b.stop(first))
        # The fixture holds this attempt open; retire the task before its node stops.
        ctx.defer("retire the held task", lambda: b.retire_task(task))
        attempt = b.wait_running(task, first)
        # D1 fast-forward delivery issues no node Git grant, so the owner may read 404 "no git grant";
        # either way it is never refused for authority (401/403). The statuses are recorded as evidence.
        own = b.grant(attempt, first)
        ctx.event("grant_owner", kind=kind, status=own.get("status"), code=own.get("code"),
                  diagnostic=own.get("diagnostic"))
        ctx.check(own.get("status") == 200 or (own.get("status") == 404 and "no git grant" in str(own.get("diagnostic"))),
                  "the owning node reads its grant, or the absence of one")
        if kind == "wrong":
            refusals = [b.grant(attempt, second), b.grant(hs.wrong_attempt(attempt), first)]
        else:
            b.revoke(first)
            refusals = [b.grant(attempt, first)]
        for refusal in refusals:
            ctx.event("grant_refused", kind=kind, status=refusal.get("status"), code=refusal.get("code"))
            ctx.check(refusal.get("status") in hs.REFUSED_STATUSES, f"the {kind} grant request is refused")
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
    b.checkpoint(attempt, repo.facts["edit"])
    handoff = b.graceful_stop(first, attempt)
    ctx.equal(handoff.get("reason"), HANDOFF_REASON, "the graceful stop records a handoff")
    # After the predecessor's result is recorded: only building the candidate fails.
    b.withhold_candidate()
    ctx.defer("restore candidate service", b.restore_candidate)
    b.start(second)
    ctx.defer("stop worker-two", lambda: b.stop(second))
    with hs.measured(ctx, "handoff_wait"):
        hold = b.wait_hold(task)
    ctx.event("handoff_held", task=task, source_commit=handoff.get("checkpoint_oid"),
              code=hold.get("code"), reason=hold.get("reason"), service="central aq-git",
              next_action="restore the source service and recheck the handoff",
              last_changed_ms=hold.get("recorded_at_ms"))
    ctx.check(type(hold.get("recorded_at_ms")) is int and hold["recorded_at_ms"] > 0,
              "the refusal carries its recorded change time")
    ctx.check((hold.get("code"), hold.get("reason")) == AQ_GIT_DOWN_HOLD
              or (hold.get("code") == "handoff_candidate_not_ready" and bool(hold.get("reason"))),
              "the successor is held with a diagnosable reason while aq-git is down")
    ctx.equal(b.attempts(task), [attempt["attempt_id"]], "a held handoff starts no attempt from the original base")
    b.restore_candidate()
    with hs.measured(ctx, "recovery_pickup"):
        successor = b.wait_running(task, second)
    row = b.handoff(attempt)
    ctx.equal(successor["base"], row.get("candidate_oid"), "recovery starts the successor from the candidate")
    ctx.check(successor["base"] != attempt["base"], "the successor never starts from the original base")
    ctx.equal(len(b.attempts(task)), 2, "exactly one successor after recovery")
    b.finish(successor)
    record_costs(ctx, b, task, (first, second))


def record_costs(ctx, backend, task, workers):
    ctx.measure("transfers", backend.transfers(task))
    ctx.measure("receipts", backend.receipts(task))
    for worker in workers:
        ctx.measure(worker["name"] + "_store_bytes", backend.store_bytes(worker))
        ctx.measure(worker["name"] + "_peak_memory_bytes", backend.peak_memory(worker))


CASES = [
    hs.Case("checkpoint-handoff", checkpoint_handoff, fixtures=("git", "plain-parent"),
            description="owner stop, recorded handoff, worker two continues from the successor candidate"),
    # Blocked on the product (see BLOCKED_PUBLICATION in scripts/handoff_stack.py): optional, so the
    # CI selection excludes it and the evidence never reports it as a pass.
    hs.Case("interrupted-publication", interrupted_publication, required=False, fixtures=("git", "plain-parent"),
            description="blocked upstream, result.publication.reconcile settles once, dependent picked up "
                        "(BLOCKED: reconcile does not apply to D1 fast-forward delivery)"),
    hs.Case("wrong-grant", refused_grant("wrong"), fixtures=("git", "plain-parent")),
    hs.Case("revoked-grant", refused_grant("revoked"), fixtures=("git", "plain-parent")),
    hs.Case("failed-handoff", failed_handoff, fixtures=("git", "plain-parent"),
            description="candidate not ready: held with the X7b reason, then one successor from the candidate"),
]


# Fixtures -----------------------------------------------------------------

def common_fixtures():
    return {
        "git": hs.Fixture("git", lambda: None if shutil.which("git") else "git is not on PATH"),
        "plain-parent": hs.Fixture("plain-parent", lambda: None),
    }


def image_fixtures(env):
    """What the image backend needs before it creates anything."""
    def tool(name):
        return lambda: None if shutil.which(name) else f"{name} is not on PATH"

    def sandbox():
        path = env.get("AQ_SANDBOX_SOCKET")
        if not path:
            return "AQ_SANDBOX_SOCKET is unset (start the dedicated rootless daemon: scripts/ci-sandbox-socket)"
        return None if os.path.exists(path) else f"no sandbox daemon socket at {path}"

    def inputs():
        for name in ("Dockerfile.worker", "vendor/worker-candidate.json", "vendor/aq-worker-source.tar.gz",
                     "scripts/handoff-fixture-agent.py", "compose.yaml", "compose.dev.yaml"):
            if not (hs.ROOT / name).is_file():
                return f"{name} is missing"
        return None

    return {
        "docker": hs.Fixture("docker", tool("docker")),
        "sandbox-socket": hs.Fixture("sandbox-socket", sandbox),
        "runtime-inputs": hs.Fixture("runtime-inputs", inputs),
    }


IMAGE_FIXTURE_NAMES = ("docker", "sandbox-socket", "runtime-inputs")


# GitHub Actions reads `::error` lines as annotations. Unlike the job log and the
# evidence artifact, a check run's annotations are readable without repository
# access, so a failed CI run states its cause where any reader can see it.
ANNOTATION_BYTES = 6000


def annotation_escape(text):
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def annotation(title, text):
    text = text if len(text) <= ANNOTATION_BYTES else "..." + text[-ANNOTATION_BYTES:]
    return f"::error title={annotation_escape(title).replace(',', '%2C').replace(':', '%3A')}::{annotation_escape(text)}"


def failure_annotations(record):
    """Annotations for a failed run, at most eight (GitHub keeps ten errors per step); already sanitized."""
    lines = []
    if record.get("outcome") == "passed":
        return lines
    for case in record.get("cases", []):
        if case.get("status") != "failed":
            continue
        steps = [entry.get("event", "") for entry in case.get("timeline", [])]
        failed = [f"{c.get('label')} exited {c.get('exit_code')}"
                  for c in (record.get("backend_identities") or {}).get("commands", []) if c.get("exit_code")]
        lines.append(annotation(f"{case['id']} failed", f"{case.get('error', '')}\n"
                                f"events: {', '.join(steps) or 'none'}\n"
                                f"measured: {', '.join(sorted(case.get('measurements') or {})) or 'none'}\n"
                                f"failed commands: {', '.join(failed[-10:]) or 'none'}"))
        found = case.get("diagnostics") or {}
        for name, node in sorted((found.get("nodes") or {}).items()):
            lines.append(annotation(f"{case['id']}: node {name} (running={node.get('running')})",
                                    node.get("log_tail") or "no log"))
        if found.get("server_log_tail"):
            lines.append(annotation(f"{case['id']}: server log", found["server_log_tail"]))
        state = {key: found[key] for key in ("handoffs", "refusals", "server_refusals", "refusal_log", "error") if found.get(key)}
        if state or case.get("diagnostics_error"):
            lines.append(annotation(f"{case['id']}: handoffs and refusals",
                                    json.dumps({**state, "diagnostics_error": case.get("diagnostics_error")},
                                               sort_keys=True)))
    if not lines or record.get("traceback"):
        lines.append(annotation("handoff run failed", f"{record.get('error', '')}\n{record.get('traceback', '')}"))
    return lines[:8]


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
    evidence = args.evidence_dir or Path(tempfile.mkdtemp(prefix="aq-handoff-evidence-"))
    if backend is None:
        import handoff_stack
        backend = handoff_stack.ImageBackend(evidence_dir=evidence)
        registered = {**common_fixtures(), **image_fixtures(os.environ)}
        cases = [hs.Case(c.name, c.run, c.required, (*IMAGE_FIXTURE_NAMES, *c.fixtures), c.description) for c in cases]
    else:
        registered = fixtures if fixtures is not None else common_fixtures()
    runner = hs.Runner(cases, registered, backend, evidence, require_all=args.require_all, argv=argv)
    status = runner.run(args.case)
    record = runner.record
    print(f"handoff: {record['outcome']}" + (f": {record['error']}" if record.get("error") else ""),
          file=sys.stderr if status else sys.stdout)
    for case in record["cases"]:
        if case["status"] == "failed":
            print(f"{case['id']}: {case['error']}", file=sys.stderr)
    if status and os.environ.get("GITHUB_ACTIONS") == "true":
        for line in failure_annotations(record):
            print(line, flush=True)
    print(f"handoff: evidence {evidence}", flush=True)
    return status


if __name__ == "__main__":
    sys.exit(main())
