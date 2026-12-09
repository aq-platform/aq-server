"""Offline timing and structural replay of the CI runs in the Dec 9 study."""

import argparse
from collections import Counter
from copy import deepcopy
from datetime import datetime, timedelta
import json
from pathlib import Path
from statistics import median
import subprocess


REPO = 1440083976
WORKFLOW = (402248984, ".github/workflows/ci.yml")
PAIRS = (
    (47887586281, 47904809823), (47868582957, 47881219606),
    (47823721846, 47829531855), (47817803048, 47826220027),
    (47813045105, 47816902847), (47797151212, 47802407822),
    (47794761152, 47800353494), (47789549686, 47793686290),
    (47785723738, 47790280374), (47774968328, 47779073482),
    (48007957060, 48019003049), (48157034744, 48168195583),
)
SHARDS = {f"tests (shard {i}/6)": f"cargo nextest run (shard {i}/6)" for i in range(1, 7)}
TEST_STEPS = {job: (step,) for job, step in SHARDS.items()} | {
    "tests (build archive)": ("cargo nextest archive --workspace", "Build selected test binaries"),
    "tests (feature-on runs)": ("cargo nextest run -p aq-updater --features test-verifier",),
    "tests (doctests)": ("cargo test --workspace --doc",),
}
HEAVY = set(TEST_STEPS) | {
    "smoke (built images)", "real daemon and standalone synthetic worker",
    "distributed recovery failure matrix", "update lifecycle suite",
}
KEEP = (HEAVY - TEST_STEPS.keys()) | {
    "aq-updater static build (musl)", "no SQLite in Cargo.lock",
    "fmt and clippy", "scoped agent contract conformance",
}
EXPECTED = KEEP | TEST_STEPS.keys() | {"tests"}
VERIFIER_MINUTES = 1
COMPARE = (
    (47949279419, 47949281703, "target is outside protected-push replay", "success"),
    (47949279419, 47959062063, "structural match", "cancelled"),
    (47949281703, 47959342575, "structural match", "cancelled"),
    (47946372659, 47959062063, "unsuccessful source", "cancelled"),
    (47946372688, 47959342575, "unsuccessful source", "cancelled"),
    (47998648737, 48019003049, "unsuccessful source", "success"),
    (48157034744, 48100258929, "target is outside protected-push replay", "success"),
    (48168662295, 48168195583, "unsuccessful source", "success"),
)


def timestamp(record, field):
    return datetime.fromisoformat(record[field].replace("Z", "+00:00"))


def minutes(delta):
    return delta.total_seconds() / 60


def interval(record, first, last):
    return minutes(timestamp(record, last) - timestamp(record, first))


def load(folder, name):
    return json.loads((folder / f"{name}.json").read_text())


def workflow_blob(history, run):
    return subprocess.check_output(
        ["git", "-C", str(history), "rev-parse", f"{run['head_sha']}:{WORKFLOW[1]}"], text=True
    ).strip()


def structural_match(source, target, evidence, source_blob, target_blob):
    """Match the recorded run shape. Runtime inputs require additional evidence."""
    if source is None:
        return "missing run"
    if any((run["workflow_id"], run["path"]) != WORKFLOW or
           any((run.get(key) or {}).get("id") != REPO for key in ("repository", "head_repository"))
           for run in (source, target)):
        return "workflow or repository identity"
    if source["event"] != "merge_group" or not source["head_branch"].startswith("gh-readonly-queue/main/"):
        return "queue provenance"
    if target["event"] != "push" or target["head_branch"] != "main":
        return "target is outside protected-push replay"
    if source["status"] != "completed" or source["conclusion"] != "success":
        return "unsuccessful source"
    if source["head_sha"] != target["head_sha"]:
        return "different SHA"
    if source_blob != target_blob:
        return "different CI definition"
    age = timestamp(target, "created_at") - timestamp(source, "updated_at")
    if age < timedelta() or age > timedelta(hours=6):
        return "source was unavailable or stale at push"
    jobs = evidence["jobs"]
    if evidence["total_count"] != len(jobs) or Counter(j["name"] for j in jobs) != Counter(EXPECTED):
        return "incomplete job inventory"
    for job in jobs:
        if (job["run_id"], job["run_attempt"], job["head_sha"]) != (
            source["id"], source["run_attempt"], source["head_sha"]
        ):
            return "job provenance"
        if (job["status"], job["conclusion"]) != ("completed", "success") or not job["runner_id"]:
            return "required job did not execute successfully"
        if timestamp(job, "completed_at") > timestamp(target, "created_at"):
            return "job finished after push"
        required = TEST_STEPS.get(job["name"], ())
        if required and not any(s["name"] in required and s["conclusion"] == "success" for s in job["steps"]):
            return "required test step did not execute successfully"
    return "structural match"


def metrics(run, jobs):
    queued = [interval(j, "created_at", "started_at") for j in jobs]
    execution = sum(interval(j, "started_at", "completed_at") for j in jobs)
    first = min(timestamp(j, "started_at") for j in jobs)
    last = max(timestamp(j, "completed_at") for j in jobs)
    return [minutes(first - timestamp(run, "created_at")), median(queued),
            execution, minutes(last - timestamp(run, "created_at"))]


def estimate(run, jobs):
    start = timestamp(run, "created_at")
    by_name = {j["name"]: j for j in jobs}
    gross = sum(interval(by_name[name], "started_at", "completed_at") for name in TEST_STEPS)
    retained = max(timestamp(by_name[name], "completed_at") for name in KEEP)
    verifier_done = (timestamp(by_name["no SQLite in Cargo.lock"], "completed_at")
                     + timedelta(minutes=VERIFIER_MINUTES))
    aggregate = by_name["tests"]
    old_ready_to_end = interval(aggregate, "created_at", "completed_at")
    # Lint and conformance may outlive the aggregate. Keep the latest completion.
    aggregate_inputs = KEEP - {"fmt and clippy", "scoped agent contract conformance"}
    aggregate_ready = max(verifier_done, *(timestamp(by_name[n], "completed_at") for n in aggregate_inputs))
    new_wall = minutes(max(retained, aggregate_ready + timedelta(minutes=old_ready_to_end)) - start)
    return gross, new_wall


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("evidence", type=Path)
    parser.add_argument("history", type=Path)
    args = parser.parse_args()
    folder = args.evidence
    contexts = {c["context"] for rule in load(folder, "main-rules")
                if rule["type"] == "required_status_checks"
                for c in rule["parameters"]["required_status_checks"] if c["integration_id"] == 15368}
    assert contexts == EXPECTED, contexts
    runs = {}
    for name in ("pushes", "queue7", "failures", "docs", "image35fa"):
        runs.update((r["id"], r) for r in load(folder, name)["workflow_runs"])
    for run_id in (47998648737, 48007957060, 48157034744):
        runs[run_id] = load(folder, run_id)

    def jobs(run_id):
        return load(folder, f"{run_id}-jobs")

    def replay(source_id, target_id):
        source, target = runs[source_id], runs[target_id]
        return structural_match(source, target, jobs(source_id),
                                workflow_blob(args.history, source), workflow_blob(args.history, target))

    print("Run ID, first-job wait, median job wait, execution, last-job wall (minutes)")
    timings = {}
    for run_id in dict.fromkeys([i for pair in PAIRS for i in pair] +
                               [47949279419, 47949281703, 47946372659, 47946372688,
                                47998648737, 48100258929, 48168662295, 48168195625]):
        ran = [j for j in jobs(run_id)["jobs"] if j["runner_id"] and j["started_at"] and j["completed_at"]]
        timings[run_id] = metrics(runs[run_id], ran)
        print(run_id, *[f"{x:.2f}" for x in timings[run_id]])
    print("Per-job median queue/push execution and total push execution (Dec 7)")
    for name in sorted(EXPECTED):
        values = [[interval(next(j for j in jobs(pair[k])["jobs"] if j["name"] == name),
                            "started_at", "completed_at") for pair in PAIRS[:10]] for k in (0, 1)]
        print(name, *(f"{x:.2f}" for x in (median(values[0]), median(values[1]), sum(values[1]))))
    print("Gross runner savings and estimated new wall")
    estimates = {}
    for source_id, target_id in PAIRS:
        decision = replay(source_id, target_id)
        assert decision == "structural match", (source_id, target_id, decision)
        target = runs[target_id]
        inventory = jobs(target_id)
        assert target["conclusion"] == "success", target_id
        assert inventory["total_count"] == len(inventory["jobs"]), target_id
        assert Counter(j["name"] for j in inventory["jobs"]) == Counter(EXPECTED), target_id
        assert all(j["conclusion"] == "success" and j["runner_id"] for j in inventory["jobs"]), target_id
        estimates[target_id] = estimate(target, inventory["jobs"])
        print(source_id, target_id, decision, *(f"{x:.2f}" for x in estimates[target_id]))
    december_7 = PAIRS[:10]
    queue_execution = sum(timings[q][2] for q, _ in december_7)
    push_execution = sum(timings[p][2] for _, p in december_7)
    gross = sum(estimates[p][0] for _, p in december_7)
    net = gross - VERIFIER_MINUTES * len(december_7)
    wall_change = [timings[p][3] - estimates[p][1] for _, p in december_7]
    print("Dec 7 queue and push execution, gross and net savings, median wall improvement")
    print(*(f"{x:.2f}" for x in (queue_execution, push_execution, gross, net, median(wall_change))))
    print("Historical counterexamples")
    for source_id, target_id, expected, target_outcome in COMPARE:
        decision = replay(source_id, target_id)
        assert (decision, runs[target_id]["conclusion"]) == (expected, target_outcome), (source_id, target_id)
        print(source_id, target_id, decision, "target", target_outcome)

    source_id, target_id = PAIRS[-1]
    source, target = runs[source_id], runs[target_id]
    definition = workflow_blob(args.history, target)
    full = jobs(source_id)
    missing_job = {"total_count": full["total_count"] - 1, "jobs": full["jobs"][1:]}
    variants = {
        "missing run": (None, {}, definition),
        "workflow or repository identity": (source | {"head_repository": {"id": 1}}, full, definition),
        "different SHA": (source | {"head_sha": runs[PAIRS[0][0]]["head_sha"]}, full, definition),
        "different CI definition": (source, full, workflow_blob(args.history, runs[PAIRS[0][0]])),
        "unsuccessful source": (source | {"conclusion": "cancelled"}, full, definition),
        "source was unavailable or stale at push": (source | {"updated_at": "2026-12-08T00:00:00Z"}, full, definition),
        "incomplete job inventory": (source, missing_job, definition),
    }

    def altered_shard(field, value, step=False):
        evidence = deepcopy(full)
        shard = next(j for j in evidence["jobs"] if j["name"] == "tests (shard 1/6)")
        record = next(s for s in shard["steps"] if s["name"] == SHARDS[shard["name"]]) if step else shard
        record[field] = value
        return source, evidence, definition

    variants["job provenance"] = altered_shard("run_attempt", 2)
    variants["required job did not execute successfully"] = altered_shard("conclusion", "skipped")
    variants["required test step did not execute successfully"] = altered_shard("conclusion", "skipped", step=True)
    for expected, (candidate, evidence, blob) in variants.items():
        assert structural_match(candidate, target, evidence, blob, definition) == expected, expected
        print("Injected evidence:", expected, "=> full")


if __name__ == "__main__":
    main()
