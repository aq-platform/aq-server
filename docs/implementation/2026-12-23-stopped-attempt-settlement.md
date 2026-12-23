# Stopped attempts without a final message

Task b836a1ab-d6cd-4855-a3ff-c0a94df9c6fd.

## Cause

A native Stopped receipt proves physical stop, not a successful harness result.
`stopped::record` finishes execution authority before the worker copies, commits,
pushes and confirms stopped source. No result means the result-driven settlement
evaluations and auto-settlements do not run. Their empty lists do not show whether
the independent stopped-attempt sweep ran: inspect `stopped_settlement` instead.

In the pinned worker source (`vendor/worker-candidate.json`),
`native/runner/codex/running.rs::report_stopped` marks the slot finishing before
sending Stopped. The slot stays held until source retention and terminal
confirmation finish. Retention failure returns before `complete_report` posts
the best-effort final-message comment. The pinned worker confirms the admitted
`SourceExport` identity, which does not require hot retention to be settled;
there is no circular hot-retention dependency in that worker path. The server's
stopped settler nevertheless previously waited for slot freedom, a 30-minute
report grace period, or execution deadline expiry before inspecting custody or reconciling effects.
Thus a failed retention/confirmation path delayed all server reconciliation and
left no explanation until one of those boundaries, even on a live worker with an
unchanged boot. A worker restart is not required.

Code inspection also identified a separate progress hazard (not established as
the production cause for these five): the settler rolled back its first transaction
before reading aq-git and only reconciled effects in the second transaction.
The sweep allows 8 seconds per attempt, while an aq-git read can take longer.
Cancellation during that read discarded all progress, leaving no settlement row.

PR1059 addresses channel credential re-adoption, not these settlement dependencies.
A lost channel command/final claim still leaves a valid stop that needs this owner.
The worker monitor can stop without a final claim on natural process exit,
execution expiry, cancellation, or a monitoring error. A live heartbeat proves
none of those absent. A terminal upload `503 database_busy` is telemetry refusal,
not execution-stop authority: it cannot by itself establish why a harness ended.
The task's observations establish lost commands for the first three attempts.
For the two same-boot attempts, the supervisor supplied exact retained result
revisions and final-comment IDs. Independent reads through `result.review.show`
and `comment.list` confirmed both results report `process_outcome: success`,
CLI exit 0 and the agent's criterion text:

| Attempt | Final message posted | Result recorded | Evidence |
| --- | --- | --- | --- |
| f743d96e | 09:29:06.906Z | 09:30:06.434Z | result ba4cf548-3187-4ec9-a573-7857d3851791; comment cbca180e-b9a1-5eff-bc52-70894e6fcd60 |
| 10d8fee0 | 09:28:21.069Z | 09:33:35.439Z | result ca2992d9-f256-47fd-9600-bb96e932f720; comment cd87c847-73aa-5203-b022-b33c50673c14 |

The exact result revisions read were
`2b8724c0720d5fea8441181c4ef1058cef3c82bc00e265bb38a600f27cb64962` and
`127ac689c7dfb29c1c584cd35f44412639265dc69e1668a16ba7644bb436163f`.
Their final messages preceded the native stops by approximately 7–9 seconds.
They did **not** end without final messages: the earlier signal was an interim
stop-before-report snapshot, especially for 10d8fee0's five-minute report delay.
No evidence links its earlier telemetry refusal to an abnormal process stop.

The supervisor confirmed worker/harness logs and worker host shells are
unavailable; the server stop receipt itself has no separate process-cause field.
The successful retained results and independently verified comments resolve the
missing-final-message question without inferring a cause from a heartbeat.
The archive is code-path evidence, not verification of the binaries deployed as
worker build 32d0684c.

## Change

A verified stop without a result now triggers ledger reconciliation immediately.
The sweep commits that progress and a typed recovery explanation before remote
Git I/O, so cancellation of a source read cannot erase effects progress.

Source still observes the existing freed-slot/deadline/report-grace boundary.
A moved task branch can contain an intermediate agent checkpoint, and even a
terminal-retention confirmation can precede the worker's result report. Neither
is permission to steal the worker's final work or a pending result. While it is
finishing, `stopped_source_recovery_required` names the supported recovery command;
after terminal custody confirmation, `stopped_report_recovery_required` explains
that the original report may still be owed. The command replays the original
source/report journal. Reported results keep their existing finishing grace.

Once the boundary is reached, existing checkpoint, task-branch and input-export
custody rules apply automatically. Claims are not released, results are not
invented and no task is retried, abandoned or disposed by this change.

## Recovery after deployment

Affected attempt/task prefixes:

| Attempt | Task |
| --- | --- |
| 50d73a43 | 895362f1 |
| b3e884ce | dde1c08d |
| ec65e753 | 3924b7cf |
| f743d96e | 7fd372a2 |
| 10d8fee0 | 72b8d979 |

Supervisor evidence added to the task thread at 09:44Z and 09:46Z reports that
all five have now settled on the existing server. The first three used the
30-minute `report_overdue` fallback (ec65e753 at 1798019110001); f743d96e and
10d8fee0 used `slot_freed` after finishing source retention. This is supplied
production evidence, not an independent live query from this sandbox. The delay
for the first three matches `REPORT_OVERDUE_MS = 1_800_000`; the empty evaluation
lists are expected for this independent sweep. The same-boot cases were observed
during the worker's normal stop-before-retention/report sequence, not proof of a
permanently stuck settler or of a database-busy-caused physical stop.

The sweep is automatic and restart-safe; no manual SQL or result submission is
required. After deployment, inspect each full attempt ID with `attempt.show`.
If central source is already pushed, the sweep records effects `quiescent` and
retention `retained`. If `stopped_source_recovery_required` remains, the operator
runs on that attempt's assigned worker, using its existing configuration files:

```sh
aq-worker --config /path/to/worker.toml reconcile-native \
  --native-config /path/to/native.json --attempt-id FULL_ATTEMPT_UUID
```

The command requires exclusive ownership of the worker's native state directory;
use the worker's normal maintenance/drain procedure before recovery rather than
running it against a live state-directory owner. Do not interrupt other running
attempts for this investigation. Resolve the command's specific retention quota
or service refusal, then replay that same command for the same attempt. This recovers its retained work and
replays pending acknowledgements; it does not start replacement work. Use full
UUIDs resolved from `attempt.show`, not the abbreviated IDs above. Preserve local
sandboxes and worktrees. Do not use retry, abandon, dispose or sandbox release
while recovery is pending (the owner's decision fdf09f76).

After recovery, the next sweep page reads custody again. Check
`stopped_settlement.evidence`, `effects`, `retention` and replacement blockers.
In-flight ledger operations still belong to their dispatch owners; an unknown
outcome is recorded as unrecoverable, never re-dispatched as a successor effect.
The five no longer require recovery according to the supervisor's evidence.
Verification on the deployed revision remains a delivery check; the command
above also documents supported recovery for recurrence.

## Regression scope

The native server integration test re-adopts a running attempt onto a new boot,
loses a channel renewal answer and observes an actual `id_conflict` on its
old-version retry even with PR1059's first-issuance fix present. It records a stop
with no result and verifies typed recovery and subsequent settlement without
restoring that channel. A companion regression proves that an intermediate moved
branch cannot discard still-unretained final work.

A real terminal-retention confirmation test verifies that its existing API can
acknowledge custody while hot retention is pending. That acknowledgement alone
must not make replacement eligible while a result can still be in flight; the
next freed-slot sweep settles it. Another test exhausts the terminal-upload pool
and observes a real `database_busy` HTTP refusal: effects still reconcile, the
blocker is actionable, and the existing legacy overdue boundary settles source.
A barrier-based cancellation test verifies that ledger progress survives an
interrupted central source read and a new sweep completes it. These exercise real
server owners and PostgreSQL, not a physical worker.

## PostgreSQL 17 verification after main integration

AQ prepared main `f3cd1baba7b00a627de89593b00475fed2ab12d0` in the managed
checkout. The overlapping settlement-test conflict was resolved by keeping both
the terminal-custody regression and main's fresh/stale worker-restart tests.
The restart tests now expect immediate effects reconciliation while retaining
the existing source boundary. No conflict markers remain in the listed path.
The repository renumbering tool moved the new migration to provisional 0349,
after main's retained-publication migration 0348.

With `CARGO_HOME=/tmp/aq-cargo`, `CARGO_TARGET_DIR=/tmp/aq-target` and nextest on
`PATH`, the PostgreSQL 17.12 sandbox passed:

```sh
cargo test -p aq-server --locked --test it_native native_offers::node_slots::stopped_settlement:: -- --nocapture
# 8 passed, 0 failed, 0 ignored
cargo nextest run -p aq-server --locked --test it_native --test it_profiled -E 'test(/^native_offers::node_slots::stopped_settlement::/) | test(/^native_offers::readoption::/) | test(/^profiled_results::pushed_ref::stopped_result::/)'
# 19 passed, 0 failed, 0 ignored; 1171 outside the selected scope
cargo fmt --all --check
cargo clippy -p aq-server --lib --test it_native --test it_profiled --locked -- -D warnings
cargo clippy -p aq-server --lib --test it_native --test it_profiled --all-features --locked -- -D warnings
# both Clippy configurations pass with warnings denied
python3 scripts/check-test-targets.py
python3 scripts/renumber-migrations.py --check
python3 scripts/migration_catalog.py
# formatting and discovery pass; no renumbering needed; catalog format 349
```

The renumbering check used a temporary verifier's Git metadata with AQ's
prepared commit as HEAD and its supplied main as origin/main. This did not
publish or update the task branch. AQ owns publication and integration of any
main revision newer than the supplied snapshot; migration numbering remains
provisional until delivery. Hosted CI and deployed-revision checks remain pending.

## Separate limitation noticed during review

The existing 4096-operation / 32 MiB inspection bounds exceed the settlement
row's 16 KiB evidence bound. Very large unresolved-operation ID lists can exceed
that row limit. This was identified by code inspection, not exercised here; the
five reported attempts have zero Graph operations. Changing that pre-existing
bound is outside this fix. Recovery advice references the existing operation
list rather than duplicating it in the evidence.
