#!/usr/bin/env python3
"""Validate an operator-projected main-sync warning/journal pair offline.

Input is the small projection in the incident runbook, never raw diagnostics.
No network, socket, database or production access is performed.
"""
import json
import re
import sys
from uuid import UUID


def require(condition):
    if not condition:
        raise ValueError("invalid evidence projection")


def identifier(value, pattern):
    require(isinstance(value, str) and re.fullmatch(pattern, value) is not None)
    return value


def uuid(value):
    require(isinstance(value, str) and str(UUID(value)) == value)
    return value


def integer(value):
    require(type(value) is int and value > 0)
    return value


def code(value):
    # Unsafe or omitted diagnostic codes remain absent, never copied verbatim.
    if isinstance(value, str) and re.fullmatch(r"[a-z0-9_]{1,64}", value):
        return value
    return None


def state(value):
    require(value is None or value in ("pending", "complete", "failed"))
    return value


def validate(data):
    warning, lookup = data["warning"], data["lookup"]
    operation = uuid(warning["operation"])
    repository = uuid(data["binding"]["repository_id"])
    binding = integer(data["binding"]["generation"])
    require(warning["reason"] == "source_git_operation_failed")
    at_ms = integer(warning["at_ms"])
    lookup_at_ms = integer(lookup["at_ms"])
    require(lookup_at_ms >= at_ms)
    require(uuid(lookup["target_operation_id"]) == operation)
    lookup_id = uuid(lookup["request_id"])
    require(lookup_id != operation)
    require(lookup["operation"] == "operation.show")
    result = {
        "attribution": "historical_open",
        "warning": {
            "at_ms": at_ms,
            "boot": identifier(warning["boot"], r"[0-9a-f-]{8,36}"),
            "revision": identifier(warning["revision"], r"[0-9a-f]{40}"),
            "project": uuid(warning["project"]),
            "operation": operation,
            "reason": "source_git_operation_failed",
            "git_error_code": code(warning.get("git_error_code")),
            "git_operation_state": state(warning.get("git_operation_state")),
        },
        "binding": {"repository_id": repository, "generation": binding},
        "lookup": {
            "at_ms": lookup_at_ms, "request_id": lookup_id,
            "target_operation_id": operation, "operation": "operation.show",
            "revision": identifier(lookup["revision"], r"[0-9a-f]{40}"),
        },
    }
    outcome = lookup["outcome"]
    require(outcome in ("found", "not_found", "unavailable"))
    result["lookup"]["outcome"] = outcome
    if outcome == "found":
        journal = lookup["journal"]
        require(uuid(journal["id"]) == operation)
        require(journal["version"] == 1)
        payload = journal["payload"]
        require(payload["operation"] == "repo.retain_ref")
        require(uuid(payload["repository_id"]) == repository)
        require(type(payload["expected_binding_generation"]) is int
                and payload["expected_binding_generation"] == binding)
        require(journal["status"] in ("pending", "complete", "failed"))
        result["lookup"]["journal"] = {
            "id": operation, "operation": "repo.retain_ref",
            "status": state(journal["status"]),
            "error_code": code((journal.get("error") or {}).get("code")),
        }
    # An operator projection cannot authenticate historical evidence or revisions.
    return result


def main():
    try:
        # Bound the projection, independently of any upstream diagnostic bounds.
        raw = sys.stdin.read(16_385)
        require(len(raw) <= 16_384)
        result = validate(json.loads(raw))
    except (ValueError, KeyError, TypeError, AttributeError):
        print("invalid evidence projection; consult the incident runbook", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
