"""Validate retained owner/post observations and print nearest-rank seconds.

Run from any directory with Python 3; no external dependencies or writes.
Acknowledgment is a receipt, not a delivery or model-consumption event.
"""

import csv
import math
from pathlib import Path
from uuid import UUID


def percentile(values, fraction):
    return sorted(values)[math.ceil(len(values) * fraction) - 1] / 1000


with Path(__file__).with_name("supervisor-latency-samples.csv").open() as source:
    rows = list(csv.DictReader(source))

assert len(rows) == 81
assert len({row["owner_message_id"] for row in rows}) == 81
for row in rows:
    assert row["scope"] in ("global", "project")
    for field in ("conversation_id", "owner_message_id", "post_id"):
        if row[field]:
            UUID(row[field])
    assert bool(row["post_id"]) == bool(row["posted_ms"])
    for field in ("accepted_ms", "acknowledged_ms", "posted_ms"):
        row[field] = int(row[field]) if row[field] else None
    assert row["accepted_ms"] is not None
    assert row["posted_ms"] is None or row["posted_ms"] >= row["accepted_ms"]
    assert row["acknowledged_ms"] is None or row["acknowledged_ms"] >= row["accepted_ms"]
assert [row["accepted_ms"] for row in rows] == sorted(row["accepted_ms"] for row in rows)

for scope, expected in (("global", (78, 69, 57)), ("project", (3, 3, 2))):
    selected = [row for row in rows if row["scope"] == scope]
    paired = [row for row in selected if row["posted_ms"] is not None]
    ordered = [row for row in paired if row["acknowledged_ms"] is not None
               and row["accepted_ms"] <= row["acknowledged_ms"] <= row["posted_ms"]]
    assert (len(selected), len(paired), len(ordered)) == expected
    print(f"{scope}: messages={len(selected)} pairs={len(paired)} "
          f"unpaired={len(selected) - len(paired)} ordered_receipts={len(ordered)}")
    for name, intervals in (
        ("accepted_to_post", [r["posted_ms"] - r["accepted_ms"] for r in paired]),
        ("accepted_to_ack", [r["acknowledged_ms"] - r["accepted_ms"] for r in ordered]),
        ("ack_to_post", [r["posted_ms"] - r["acknowledged_ms"] for r in ordered]),
    ):
        print(f"  {name}: n={len(intervals)} "
              f"p50={percentile(intervals, 0.5):.3f}s "
              f"p95={percentile(intervals, 0.95):.3f}s")
    for row in ordered:
        assert ((row["acknowledged_ms"] - row["accepted_ms"])
                + (row["posted_ms"] - row["acknowledged_ms"])
                == row["posted_ms"] - row["accepted_ms"])
