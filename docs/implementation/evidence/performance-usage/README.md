# Performance usage query evidence

PostgreSQL 17.12, task sandbox, 26 December 2026. Baseline:
`2343d8b356fd046921332e95e068aeb8a4142235`. These are synthetic SQL load
measurements, not a measurement of the live dashboard. Production counts/access
were requested from the supervisor; none were available when this evidence was
captured. Production sizes are assumed: the supervisor requested several million
events and facts, hundreds of thousands of attempts/receipts, and 30+ days of history
with a dense recent week. This fixture meets those requested sizes. Confirm the
actual production counts and live response after delivery. The sandbox has two
CPU cores and 6 GiB RAM; PostgreSQL uses 32 MiB shared buffers. `max_wal_size` was
reduced to 128 MiB during loading to fit its separate 2 GiB temporary filesystem.

The existing observation statement budget is **3 seconds**, and the usage section
budget is **4 seconds**. Neither is increased. Usage queries share one read-only
repeatable-read transaction and run sequentially within that section.

| Table | Rows | Within default week |
| --- | ---: | ---: |
| observation_events | 4,400,000 | 1,200,000 |
| observation_facts | 3,400,000 | 1,000,000 (by event receipt time) |
| observation_call_heads | 3,000,000 | 600,000 first canonical receipts |
| execution_attempts | 400,000 | 400,000 with canonical evidence |
| profiled_launches | 400,000 | 400,000 eligible at cutoff |
| admission_source_observations | 400,000 | 10 projects |
| intelligence_attempt_selections | 400,000 | 400,000 eligible at cutoff |
| profiled_started_receipts | 400,000 | 80,000 |

`internal_tasks`, `observation_sources` and `profiled_authority_hot` are empty in
this SQL fixture. The separate HTTP regression uses real canonical accounting
facts and source registration. SQL load facts contain synthetic padding rather
than wire-valid accounting data; this fixture measures SQL, not Rust pricing or
end-to-end response serialization. Observation records carry 2 KiB of padding,
facts 1 KiB. There are 400,000 corrections, including corrections of old calls
that must stay outside the report window. Cutoff is 4,000,000,000 ms; the seven-day
start is 3,395,200,000 ms. Historical receipts span days 8–35 before the cutoff;
800,000 original events and all 400,000 corrections fall in the recent week.
The measured event span is 34.468 days; exact counts are retained in
[row-counts.txt](row-counts.txt). Row limits include the existing truncation
sentinel: 2,049 attempts and 8,193 calls.

| Query | Before, generic plan | After, custom plan | Existing statement budget |
| --- | ---: | ---: | ---: |
| Attempt coverage | 59,262.149 ms | 1,156.427 ms | 3,000 ms |
| Canonical calls and corrections | 70,638.985 ms | 901.937 ms | 3,000 ms |
| Sequential SQL total | 129,901.134 ms | 2,058.364 ms | 4,000 ms section |

Full `EXPLAIN (ANALYZE, BUFFERS, SETTINGS)` output is retained in
[before-attempts.txt](before-attempts.txt), [before-calls.txt](before-calls.txt),
[after-attempts.txt](after-attempts.txt), and [after-calls.txt](after-calls.txt).
Timings were collected after fixture loading and Clippy finished, with no
concurrent build. Times still vary with cache state. They are observations,
not assertions in tests. With `statement_timeout=3000` the original generic
attempt and call queries each exit 3 from psql with
`canceling statement due to statement timeout`; see
[before-budget-attempts.txt](before-budget-attempts.txt) and
[before-budget-calls.txt](before-budget-calls.txt). The after queries both finish
with that same budget. The first statistics-enabled run also finished in budget
(1,523.588 ms attempts plus 1,252.297 ms calls); the table records the subsequent
full-migration verification run.

The old attempt query materializes all eligible events, aggregates every attempt,
and joins the week's metadata before limiting the result. A generic prepared plan
also retains nullable scope predicates and the task-only sort. The replacement
bounds eligible attempts in report order, then counts unresolved events only for
those attempts. A covering partial index supplies canonical evidence IDs without
reading observation JSON. The call-window index excludes corrections and matches
the full receipt ordering, so finding original calls no longer reads and discards
recent correction history. The existing latest-fact lookup continues to apply
corrections as of the cutoff, retaining original call ownership and window.

Indexes and custom planning alone were insufficient at this larger size: the
call query still took 26,880.613 ms; its
[plan without expression statistics](without-statistics-calls.txt) estimated
6,016 canonical events against 800,000 actual rows. It chose a bitmap scan,
joined 600,000 calls, and sorted the whole window before applying the limit.
The migration adds statistics on the superseded-event expression and runs
`ANALYZE` immediately, so an existing busy ledger benefits on upgrade. With the
correct null fraction, the planner chooses the ordered partial index and stops
the joins at the call limit. Regular autovacuum/ANALYZE maintains these statistics.

Custom planning is local to the usage transaction. Parameter-sensitive scope and
ordering must be resolved before the scan. The real route regression configures
its disposable database to prefer generic plans and checks the default HTTP request still
returns corrected usage data.

## Reproduce

Use only a **disposable**, fully migrated database with at least 12 GiB available
for data and indexes, plus WAL and test databases. The task sandbox's 2 GiB
PostgreSQL tmpfs needed a disk-backed tablespace under `/tmp`; all measured tables
and indexes lived there for both before and after measurements. The fixture
bypasses foreign-key/owner triggers for synthetic rows, retaining table checks
and the real indexes. Do not run it on an application database.

```sh
E=docs/implementation/evidence/performance-usage
Q=crates/aq-server/src/dashboard_api/performance
mkdir -p /tmp/usage-before
# In a Git checkout, extract the actual baseline queries:
git show 2343d8b356fd046921332e95e068aeb8a4142235:$Q/usage_attempts.sql > /tmp/usage-before/usage_attempts.sql
git show 2343d8b356fd046921332e95e068aeb8a4142235:$Q/usage_calls.sql > /tmp/usage-before/usage_calls.sql
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 -f "$E/seed.sql"
# If migrated with this fix, remove its indexes and expression statistics
# before recording the baseline. Skip this on a database migrated to the baseline.
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 \
  -c 'DROP INDEX performance_usage_canonical_window' \
  -c 'DROP INDEX performance_usage_evidence_window' \
  -c 'DROP STATISTICS performance_usage_canonical_statistics'
python3 "$E/explain.py" --query-dir /tmp/usage-before --output-dir /tmp/usage-before-plans \
  --plan-mode force_generic_plan --statement-timeout-ms 0
# Expected failure: both original queries exceed the production budget.
python3 "$E/explain.py" --query-dir /tmp/usage-before --output-dir /tmp/usage-before-budget \
  --plan-mode force_generic_plan --statement-timeout-ms 3000
# Reinstall this fix's migration on this disposable database only.
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 -f crates/aq-server/migrations/*_performance_usage_windows.sql
python3 "$E/explain.py" --query-dir "$Q" --output-dir /tmp/usage-after-plans \
  --plan-mode force_custom_plan --statement-timeout-ms 3000
```

The frozen baseline attempt query was also compared to the replacement with symmetric
`EXCEPT ALL`, checking every output column and the row-limit boundary. Fleet,
project, task, an attempt with no events in the window, a dense historical window,
and an empty window all returned zero differences; see [comparison.txt](comparison.txt).
