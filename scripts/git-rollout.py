#!/usr/bin/env python3
"""Summarize staged Git readiness from protected X8 qualification evidence."""

import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys


def load_neighbor(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


qualification = load_neighbor("git-qualification")
release = load_neighbor("release-pair")

PILOTS = {
    "lfs": ("pinned_logo", "private_publication"),
    "single_child": ("submodule_checkpoint",),
    "six_children": ("six_pins",),
    "mixed": ("pinned_logo", "private_publication", "submodule_checkpoint", "six_pins",
              "docker_desktop_copyback"),
}


def inspect(report_dir, candidate, mode):
    path = qualification.report_path(report_dir, candidate["digest"])
    if not path.exists():
        return {}, None
    raw = path.read_bytes()
    report = json.loads(raw)
    if (report.get("schema"), report.get("mode"), report.get("candidate")) != (
            qualification.SCHEMA, mode, candidate):
        raise ValueError("qualification report belongs to another candidate, mode or schema")
    stages = report["stages"]
    for name, stage in stages.items():
        expected = {"candidate": candidate, "mode": mode, "stage": name}
        if stage.get("subject") != expected:
            raise ValueError("qualification stage belongs to another candidate, mode or stage")
        if stage["status"] not in ("pass", "fail", "pending"):
            raise ValueError("unknown qualification status")
    return stages, "sha256:" + hashlib.sha256(raw).hexdigest()


def live_status(name, stage, mode):
    if mode == "fixture":
        return {"status": "pending", "outcome": "fixture_only", "prerequisite": "protected_qualification"}
    if stage is None:
        return {"status": "pending", "outcome": "not_checked", "prerequisite": name}
    result = {key: stage.get(key) for key in ("status", "outcome", "prerequisite", "checked_at", "next_check_at")}
    if stage["status"] != "pass":
        return result
    evidence = stage.get("evidence", {})
    if name in ("submodule_checkpoint", "docker_desktop_copyback") and evidence.get("runtime") != "docker_desktop":
        result.update(status="pending", outcome="desktop_evidence_missing", prerequisite="docker_desktop")
    return result


def summarize(report_dir, candidate, mode, receipt=None):
    recorded, report_digest = inspect(report_dir, candidate, mode)
    stages = {name: live_status(name, recorded.get(name), mode) for name in qualification.STAGES}
    copyback = stages["docker_desktop_copyback"]
    if copyback["status"] == "pass":
        checkpoint = recorded.get("submodule_checkpoint", {}).get("evidence", {})
        handoff = {key: checkpoint.get(key) for key in ("build_node", "restore_node", "child_commit")}
        if (stages["submodule_checkpoint"]["status"] != "pass" or not all(handoff.values())
                or recorded["docker_desktop_copyback"]["evidence"].get("cold_handoff") != handoff):
            copyback.update(status="pending", outcome="cold_handoff_changed", prerequisite="docker_desktop_copyback")
    pilots = {}
    # The regular CI upgrade and two-worker checks own the ordinary baseline.
    # Qualification has no effect on that path, or on an already admitted task.
    for name, sources in PILOTS.items():
        statuses = [stages[source]["status"] for source in sources]
        status = "fail" if "fail" in statuses else "pending" if "pending" in statuses else "pass"
        pilots[name] = {"status": status, "requires": list(sources)}
    return {
        "schema": "aq-git-rollout-1", "candidate": candidate, "qualification_mode": mode,
        "qualification_report_sha256": report_digest,
        "release_run": {key: receipt[key] for key in ("run_id", "run_attempt", "supervisor_digest")} if receipt else None,
        "ordinary": {"qualification_required": False}, "pilots": pilots, "live_stages": stages,
        "fixture_stages": {name: stage["status"] for name, stage in recorded.items()} if mode == "fixture" else {},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report-dir", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--digest", required=True)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--features", help="published feature set for the protected release receipt")
    source.add_argument("--fixture", action="store_true")
    args = parser.parse_args()
    args.output.unlink(missing_ok=True)
    try:
        if not qualification.SHA.fullmatch(args.commit) or not qualification.DIGEST.fullmatch(args.digest):
            raise ValueError("expected an exact commit and OCI image digest")
        receipt = None
        if not args.fixture:
            receipt = release.load_receipt(args.commit, args.features)
            if receipt["server_digest"] != args.digest:
                raise ValueError("image digest does not match the protected release receipt")
        summary = summarize(args.report_dir, {"commit": args.commit, "digest": args.digest},
                            "fixture" if args.fixture else "trusted", receipt)
    except (ValueError, KeyError, TypeError, OSError, subprocess.CalledProcessError):
        print("git-rollout: refused invalid or unavailable release or qualification evidence", file=sys.stderr)
        return 2
    args.output.parent.mkdir(parents=True, exist_ok=True)
    tmp = args.output.with_suffix(".tmp")
    tmp.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    tmp.replace(args.output)
    return 0


if __name__ == "__main__":
    sys.exit(main())
