#!/usr/bin/env python3
"""Check the worker-machine/v1 fixtures against schema.json."""
import copy
import json
from pathlib import Path

import jsonschema

HERE = Path(__file__).resolve().parent
schema = json.loads((HERE / "schema.json").read_text())
jsonschema.Draft202012Validator.check_schema(schema)
fixtures = sorted((HERE / "fixtures").glob("*.json"))
assert len(fixtures) == 2, fixtures
for path in fixtures:
    jsonschema.validate(json.loads(path.read_text()), schema)

base = json.loads(fixtures[0].read_text())


def invalid(edit):
    body = copy.deepcopy(base)
    edit(body)
    try:
        jsonschema.validate(body, schema)
    except jsonschema.ValidationError:
        return
    raise AssertionError("expected an invalid report")


invalid(lambda b: b.update(cpu_busy_bps=10001))
invalid(lambda b: b.update(source="windows"))
invalid(lambda b: b.update(extra=1))
invalid(lambda b: b["sandbox_admission"].update(code="Disk full"))
print("worker-machine-1: 2 fixtures and 4 invalid cases checked")

# Optional node journal snapshot; old payloads above remain readable.
slot_report = copy.deepcopy(base)
slot_report["slot_availability"] = {
    "node_id": "00000000-0000-0000-0000-000000000001",
    "boot_id": "00000000-0000-0000-0000-000000000002",
    "observed_at_ms": base["observed_at_ms"],
    "unavailable": [{"slot": slot, "code": "local_recovery", "since_ms": 0} for slot in range(1, 8)],
}
jsonschema.validate(slot_report, schema)
slot_report["slot_availability"]["unavailable"] = []
jsonschema.validate(slot_report, schema)
invalid(lambda b: b.update(slot_availability={**slot_report["slot_availability"], "unavailable": [{"slot": 0, "code": "local_recovery", "since_ms": 0}]}))
print("worker-machine-1: optional recovery snapshot, all-clear and invalid slot checked")
