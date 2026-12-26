# Performance usage query evidence

PostgreSQL 17.12, task sandbox, 26 December 2026. Baseline:
`5f1710057831f7473a415103ac75776d8c1c54b2`. These are synthetic SQL load
measurements, not a measurement of the live dashboard. Production counts/access
were requested from the supervisor; none were available when this evidence was
captured. The working assumption is that a million-event ledger is a useful
production-scale stress case. Confirm the counts and live response after delivery.

The existing observation statement budget is **3 seconds**, and the usage section
budget is **4 seconds**. Neither is increased. Usage queries share one read-only
repeatable-read transaction and run sequentially within that section.

| Table | Rows | Within default week |
| --- | ---: | ---: |
| observation_events | 1,100,000 | 200,000 |
| observation_facts | 600,000 | 150,000 (by event receipt time) |
| observation_call_heads | 500,000 | 50,000 first canonical receipts |
| execution_attempts | 100,000 | 100,000 with canonical evidence |
| profiled_launches | 100,000 | 100,000 eligible at cutoff |
| admission_source_observations | 100,000 | 10 projects |
| intelligence_attempt_selections | 100,000 | 100,000 eligible at cutoff |
| profiled_started_receipts | 100,000 | 10,000 |

`internal_tasks`, `observation_sources` and `profiled_authority_hot` are empty in
this SQL fixture. The separate HTTP regression uses real canonical accounting
facts and source registration. SQL load facts contain synthetic padding rather
than wire-valid accounting data; this fixture measures SQL, not Rust pricing or
end-to-end response serialization. Observation records carry 2 KiB of padding,
facts 1 KiB. There are 100,000 corrections, including corrections of old calls
that must stay outside the report window. Cutoff is 2,000,000,000 ms; the seven-day
start is 1,395,200,000 ms. Row limits include the existing truncation sentinel:
2,049 attempts and 8,193 calls.

| Query | Before, generic plan | After, custom plan | Existing statement budget |
| --- | ---: | ---: | ---: |
| Attempt coverage | 3,160.013 ms | 279.765 ms | 3,000 ms |
| Canonical calls and corrections | 924.307 ms | 808.854 ms | 3,000 ms |
| Sequential SQL total | 4,084.320 ms | 1,088.619 ms | 4,000 ms section |

Full `EXPLAIN (ANALYZE, BUFFERS, SETTINGS)` output is retained in
[before-attempts.txt](before-attempts.txt), [before-calls.txt](before-calls.txt),
[after-attempts.txt](after-attempts.txt), and [after-calls.txt](after-calls.txt).
Times vary with cache state and concurrent compilation. They are observations,
not assertions in tests. With `statement_timeout=3000` the original generic
attempt query exits 3 from psql with `canceling statement due to statement timeout`.
The after queries both finish with that same budget.

The old attempt query materializes all eligible events, aggregates every attempt,
and joins the week's metadata before limiting the result. A generic prepared plan
also retains nullable scope predicates and the task-only sort. The replacement
bounds eligible attempts in report order, then counts unresolved events only for
those attempts. A covering partial index supplies canonical evidence IDs without
reading observation JSON. The call-window index excludes corrections and matches
the full receipt ordering, so finding original calls no longer reads and discards
recent correction history. The existing latest-fact lookup continues to apply
corrections as of the cutoff, retaining original call ownership and window.

Custom planning is local to the usage transaction. This matters independently of
the indexes: forcing a generic plan on the rewritten attempt query still took
21,604.960 ms on this fixture. Parameter-sensitive scope and ordering must be
resolved before the scan. The real route regression configures its disposable
database to prefer generic plans and checks the default HTTP request still
returns corrected usage data.

## Reproduce

Use only a **disposable**, fully migrated database with at least 3 GiB available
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
git show 5f1710057831f7473a415103ac75776d8c1c54b2:$Q/usage_attempts.sql > /tmp/usage-before/usage_attempts.sql
git show 5f1710057831f7473a415103ac75776d8c1c54b2:$Q/usage_calls.sql > /tmp/usage-before/usage_calls.sql
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 -f "$E/seed.sql"
# If the disposable database was migrated with this fix, remove just its indexes
# before recording the baseline. Skip this on a database migrated to the baseline.
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 \
  -c 'DROP INDEX performance_usage_canonical_window' \
  -c 'DROP INDEX performance_usage_evidence_window'
python3 "$E/explain.py" --query-dir /tmp/usage-before --output-dir /tmp/usage-before-plans \
  --plan-mode force_generic_plan --statement-timeout-ms 0
# Expected failure: attempt query exceeds the production budget.
python3 "$E/explain.py" --query-dir /tmp/usage-before --output-dir /tmp/usage-before-budget \
  --plan-mode force_generic_plan --statement-timeout-ms 3000
# Reinstall this fix's migration on this disposable database only.
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 -f crates/aq-server/migrations/*_performance_usage_windows.sql
ANALYZE_SQL='ANALYZE observation_events'
psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 -c "$ANALYZE_SQL"
python3 "$E/explain.py" --query-dir "$Q" --output-dir /tmp/usage-after-plans \
  --plan-mode force_custom_plan --statement-timeout-ms 3000
```

The frozen baseline queries were also compared to the replacement with symmetric
`EXCEPT ALL`, checking every output column and the row-limit boundary. Fleet,
project, task, an attempt with no events in the window, a dense historical window,
and an empty window all returned zero differences.
