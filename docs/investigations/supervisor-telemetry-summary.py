"""Summarize the retained 982-turn supervisor telemetry sample (2026-12-12/13).

Run from any directory with Python 3; no external dependencies or writes.
Source: AQ knowledge 2d6c08ce (summary) and its five raw CSV parts, exported by
the global supervisor with session.supervisor.telemetry. Times are Unix ms.
The rows carry no owner message, wake or reply IDs and no cause_at_ms, so they
measure wake-to-turn intervals, not owner-message-to-first-post latency.
Percentiles are nearest-rank. Intervals per wake turn do not overlap:
  delivery = delivered - ready      (paste into the CLI, after cursors saved)
  pickup   = start - delivered      (CLI records the input as a turn start)
  turn     = finish - start         (model + tools + harness until end_turn)
tool_ms is a sum of per-call spans; parallel calls can overlap, so it is
reported only as an upper bound on tool wall time inside the turn.
"""

import csv
import math
from collections import Counter
from pathlib import Path

NAMES = {"ea57": "global", "0890": "aq-server", "fa8e": "aq-worker"}


def pct(values, fraction):
    ordered = sorted(values)
    return ordered[max(math.ceil(len(ordered) * fraction) - 1, 0)]


def line(label, values, scale=1000, unit="s"):
    if not values:
        return f"  {label}: n=0"
    return (f"  {label}: n={len(values)} p50={pct(values, .5) / scale:.3f}{unit} "
            f"p95={pct(values, .95) / scale:.3f}{unit} max={max(values) / scale:.3f}{unit}")


path = Path(__file__).with_name("supervisor-telemetry-turns-2026-12-12.csv")
with path.open() as source:
    rows = list(csv.DictReader(source))
for row in rows:
    for key in ("ready_ms", "delivered_ms", "start_ms", "finish_ms"):
        row[key] = int(row[key]) if row[key] else None
    for key in ("new_instance", "digest_unchanged", "aborted", "model_spans", "input_tokens",
                "output_tokens", "cache_read", "cache_write", "max_context", "tool_spans",
                "tool_ms"):
        row[key] = int(row[key])

assert len(rows) == 982
assert Counter(r["conv4"] for r in rows) == {"ea57": 484, "0890": 370, "fa8e": 128}
assert all(r["start_ms"] is not None for r in rows)
assert sum(r["finish_ms"] is None for r in rows) == 2
assert sum(r["digest_unchanged"] for r in rows) == 14
assert sum(r["aborted"] for r in rows) == 0
assert all((r["wake"] == "none") == (r["ready_ms"] is None) for r in rows)
assert sum(r["turn8"].startswith("01a2") for r in rows) == 51
assert len({(r["conv4"], r["turn8"]) for r in rows}) == 975  # 8-char v7 prefixes collide
assert all(r["ready_ms"] is None or r["ready_ms"] <= r["delivered_ms"] <= r["start_ms"]
           for r in rows)
start, end = min(r["start_ms"] for r in rows), max(r["finish_ms"] or 0 for r in rows)
print(f"window_ms={start}..{end} turns={len(rows)} "
      "turn_finished_events=1096 (114 finishes without a retained start are not rows)")
print("launch:", dict(Counter(r["launch"] for r in rows)))
print("wake:", dict(Counter(r["wake"] for r in rows)))


def tail(row):
    # From 2026-12-13 04:11:38Z both project supervisors relaunched with
    # UUIDv7 turn IDs, input_tokens that include cache reads and no cache
    # writes (the Codex shape in session/telemetry/native.rs); none of those
    # turns is attributed to a wake.
    return row["turn8"].startswith("01a2")


def cause(row):
    if tail(row) and row["launch"] == "-":
        return "unattributed_tail"
    if row["launch"] != "-":
        return "launch"
    if "owner_mail" in row["wake"]:
        return "owner_mail"
    if "inbox_mail" in row["wake"]:
        return "inbox_mail"
    if "digest" in row["wake"]:
        return "digest"
    return row["wake"]  # nudge or none (follow-on turn without a wake)


for conv in ("ea57", "0890", "fa8e"):
    mine = sorted((r for r in rows if r["conv4"] == conv), key=lambda r: r["start_ms"])
    print(f"\n{NAMES[conv]} ({conv}): turns={len(mine)}")
    previous = None
    for r in mine:
        r["queued"] = (previous is not None and previous["finish_ms"] is not None
                       and r["ready_ms"] is not None
                       and r["ready_ms"] - previous["finish_ms"] < 1000)
        previous = r
    for group in ("owner_mail", "inbox_mail", "digest", "nudge", "none", "launch",
                  "unattributed_tail"):
        sel = [r for r in mine if cause(r) == group]
        if not sel:
            continue
        done = [r for r in sel if r["finish_ms"] is not None]
        woke = [r for r in sel if r["ready_ms"] is not None]
        print(f" {group}: n={len(sel)} ready<1s_after_previous_finish="
              f"{sum(r['queued'] for r in woke)}")
        print(line("delivery", [r["delivered_ms"] - r["ready_ms"] for r in woke]))
        print(line("pickup", [r["start_ms"] - r["delivered_ms"] for r in woke]))
        print(line("ready_to_finish", [r["finish_ms"] - r["ready_ms"] for r in woke
                                       if r["finish_ms"] is not None]))
        print(line("turn", [r["finish_ms"] - r["start_ms"] for r in done]))
        print(line("tool_sum", [r["tool_ms"] for r in done]))
        print(line("turn_minus_tool_sum",
                   [r["finish_ms"] - r["start_ms"] - r["tool_ms"] for r in done]))
        print(line("model_spans", [r["model_spans"] for r in sel], 1, ""))
        print(line("cache_write_tokens", [r["cache_write"] for r in sel], 1, ""))
        print(line("max_context_tokens", [r["max_context"] for r in sel], 1, ""))
    claude = [r for r in mine if not tail(r)]
    read = sum(r["cache_read"] for r in claude)
    write = sum(r["cache_write"] for r in claude)
    raw = sum(r["input_tokens"] for r in claude)
    print(f" cache (anthropic shape, n={len(claude)}): read={read} write={write} "
          f"uncached_input={raw} read_share={read / (read + write + raw):.4f} "
          f"output={sum(r['output_tokens'] for r in claude)}")
    codex = [r for r in mine if tail(r)]
    if codex:
        read = sum(r["cache_read"] for r in codex)
        total = sum(r["input_tokens"] for r in codex)
        print(f" cache (tail, input includes cached, n={len(codex)}): read={read} "
              f"input={total} read_share={read / total:.4f}")
    print(line("max_context_all_turns", [r["max_context"] for r in mine], 1, ""))
    over = [r for r in mine if r["finish_ms"] is not None
            and r["tool_ms"] > r["finish_ms"] - r["start_ms"]]
    print(f" turns_with_tool_sum_over_turn={len(over)}")

print("\nrestarts and the first wake after each:")
for r in sorted((r for r in rows if r["launch"].startswith("restar")),
                key=lambda r: r["start_ms"]):
    after = [x for x in rows if x["conv4"] == r["conv4"] and x["start_ms"] > r["start_ms"]
             and x["ready_ms"] is not None]
    nxt = min(after, key=lambda x: x["start_ms"], default=None)
    gap = (f"{(nxt['ready_ms'] - r['start_ms']) / 1000:.1f}s {nxt['wake']}" if nxt
           else "none (unattributed tail)")
    print(f" {NAMES[r['conv4']]} {r['turn8']} {r['launch']} start={r['start_ms']} "
          f"first_wake_after={gap}")

print("\nunchanged-digest wakes:")
digests = Counter(NAMES[r["conv4"]] for r in rows if "digest" in r["wake"])
unchanged = Counter(NAMES[r["conv4"]] for r in rows if r["digest_unchanged"])
for name in ("global", "aq-server", "aq-worker"):
    print(f" {name}: digest_wakes={digests[name]} unchanged={unchanged[name]}")
for conv in ("0890", "fa8e"):
    times = sorted(r["delivered_ms"] for r in rows if r["conv4"] == conv and r["digest_unchanged"])
    gaps = [(b - a) / 60000 for a, b in zip(times, times[1:])]
    print(f" {NAMES[conv]} gaps_between_unchanged_min={[round(g, 1) for g in gaps]}")
unchanged_rows = [r for r in rows if r["digest_unchanged"] and r["finish_ms"] is not None]
print(line("unchanged_digest_turn", [r["finish_ms"] - r["start_ms"] for r in unchanged_rows]))
print(f" unchanged_digest_output_tokens={sum(r['output_tokens'] for r in unchanged_rows)} "
      f"model_spans={sum(r['model_spans'] for r in unchanged_rows)}")
