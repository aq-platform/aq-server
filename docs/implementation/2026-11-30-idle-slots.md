# Idle slots, provider availability and worker report admission

This investigation uses the pinned incident evidence and the source in this
workspace. It does not reproduce the production fleet or establish why a
particular laptop poll advertised zero slots.

## Findings against the incident evidence

1. **Idle fleet slots:** the reported 20/8/12 totals cannot be independently
   checked here. Capacity totals come from server slot settings and compute
   occupancy. In `profiled_execution/producer/workflow.rs`,
   `zero_available_slots` instead means `request.available.slots == 0` for
   that individual poll. Occupied slots may poll for cancellation while other
   slots are idle. Fleet idleness alone does not contradict that decision.

2. **Providers unavailable while agents run:** the dashboard previously counted
   only `Binding.available`. Qualified per-attempt material delivery deliberately
   records `available=false` with a `preparation` (`profiled_execution/presence`
   and `aq-intelligence-config/src/material.rs`). Selection accepts that fresh
   preparation when its profile, revision, worker target and delivery adapter
   match (`aq-selection/src/select.rs`). The dashboard omitted this case, so
   it could report `credential_unavailable_on_nodes` for usable providers.
   The read now includes provisionable bindings, bounds their freshness by
   preparation expiry, and excludes offline/revoked nodes. The dashboard
   availability projection is not an input to the native poll's zero-slot
   decision; the proposed causal link through that projection is refuted.

3. **Worker report 503s:** `/v1/worker/control` and the environment routes fell
   through to the general admission semaphore. General saturation could refuse
   them before their handlers ran. They now share a reserved four-request
   report budget independent of polling, general and terminal budgets.
   Environment routes also use the existing control database pool, as machine
   control already did. Host-terminal requests now use the terminal interactive
   budget. Material presence and inventory already had separate admission lanes;
   the log alone does not prove that credential reports went stale.

4. **Slow latest-event query:** the existing `(attempt_id, recorded_at_ms)`
   performance index is partial, with a decision/event-kind predicate absent
   from the correlated `max(recorded_at_ms)` query. The attempt/sequence index
   does not supply timestamp ordering. Migration 212 adds an unfiltered
   `(attempt_id, recorded_at_ms DESC)` index so PostgreSQL can retrieve the
   maximum with an ordered index lookup. Actual production query latency and
   its contribution to request saturation remain unmeasured here.

5. **Laptop underutilization:** the supplied running count is not sufficient to
   identify why that worker advertised zero or whether all idle slots polled.
   The worker implementation and live poll/inventory history are not available
   in this workspace. Report-budget isolation removes a demonstrated server
   refusal path, but it is not proof that the live laptop now fills its slots.

The additional `task_assembly_contention` evidence means another assembler
holds the task claim. The current code skips that task and searches for another;
claims and slot permits are released by RAII. The task-claim gate takes only a
task ID; it has no age condition or separate lock for new tasks. The count alone does not
establish a stuck assembler; live assembly durations would be needed to prove
that. No unrelated task or scheduling policy was changed.

## Regression coverage

- `admission_lanes::worker_reports_progress_while_polling_general_bulk_and_terminal_output_are_full`
  fills all four competing budgets, checks their 503 refusals, and checks that
  machine control and environment reports still return 200, without sleeps.
- `tests::capacity::provider_counts_per_attempt_delivery_and_rejects_stale_or_mismatched_readiness`
  checks per-attempt credentials, expiry, revision/adapter mismatch, installed
  credentials, and counting multiple bindings on one node once.
- `native_offers::routed::routed_task_is_offered_on_the_level_document_of_its_class`
  captures a zero-slot cancellation poll as a positive control, then requires
  admission on the routed level within 30 seconds with an advertised idle slot
  and no `zero_available_slots` decision.
- `migration_catalog::latest_observation_event_has_an_unfiltered_ordered_index`
  checks the maximum-event query plan can use the new index.

The routed admission and SQL-plan regressions require PostgreSQL. Their
runtime outcomes, and all commands actually run, are reported in the task
result; they must not be inferred from the existence of these tests.

## Local verification outcomes (previous attempt)

All Cargo commands used `export CARGO_TARGET_DIR=/tmp/aq-target` first. Cargo
registry/download caches and Python bytecode are under `/tmp`; no build output
was added to the workspace.

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-server --locked --test it_server admission_lanes::` | Passed: 3 tests, including reserved worker report capacity. |
| `cargo test -p aq-swarm --locked capacity --lib` | Passed: 8 tests, including provisionable credentials and preparation freshness. |
| `cargo test -p aq-machine-control --locked offer_assembly --lib` | Passed: 3 tests covering task/slot claim release, bounds and freshness. |
| `cargo test -p aq-server --locked --test it_native native_offers::routed::routed_task_is_offered_on_the_level_document_of_its_class -- --exact` | Compiled; exit 101 at fixture setup: `DATABASE_URL` unset. Admission assertions did not run. |
| `cargo test -p aq-server --locked --test it_schema migration_catalog::` | Compiled; 5 passed, 2 failed at fixture setup with `DATABASE_URL` unset, including the new query-plan test. Exit 101. |
| `cargo fmt --all --check` | Passed, exit 0. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed, exit 0. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed, exit 0. |
| `cargo clippy -p aq-server --locked --features project_environments --lib --test it_server -- -D warnings` | Passed, exit 0. |
| `python3 scripts/migration_catalog.py` | Passed, exit 0; latest migration 212. |
| `python3 scripts/build-budget.py` | Passed ceiling checks, exit 0: 74 test binaries, 114,497 server library lines. No `origin/main` comparison available. |
| `python3 scripts/renumber-migrations.py --check` | Unavailable, exit 2: workspace has no Git metadata or `origin/main`. |
| `aq comment list --task 1ae11794-b39c-4897-a0b2-10b7f23314c2 --limit 10 --json` | Read succeeded; only the supplied owner comment was present. |

The database-backed dashboard and feature-on environment suites were not run
because PostgreSQL/`DATABASE_URL` are unavailable. No production latency,
provider read, slot advertisement, or post-deployment admission was verified.
No fetch/merge, commit, push, deployment, AQ result-client submission or task
state mutation was performed. The source diff was reviewed against saved
originals because this workspace has no Git metadata.

## Required-check retry

The retained delivery's failed check names
`migration_catalog::latest_observation_event_has_an_unfiltered_ordered_index`.
Source inspection identifies a fixture setup defect: `TestDb::create()` creates
an empty database, and `TestDb::pool()` only connects to it. Neither applies
migrations, so the test tried to explain a query against an absent
`observation_events` table. The regression now initializes `TestDb::store()`
and borrows its migrated pool through `store_pool()`, before opening the
transaction and checking the query plan. Migration 212 and the query-plan
assertion are unchanged.

This retry has no Git metadata or `/aq/main` comparison copy, and no PostgreSQL
installation or `DATABASE_URL`. An attempt to prepare PostgreSQL dependency
downloads under `/tmp` failed because the sandbox refuses APT's user/group
switches. No database-backed assertion or production recovery can be claimed
from this environment. The earlier verification table records the previous
attempt; retry check outcomes are recorded below.

All retry Cargo commands used `CARGO_TARGET_DIR=/tmp/aq-target`. Downloaded
Cargo caches and generated Python bytecode were relocated under `/tmp`; no
build output or cache is retained in the workspace.

| Exact command | Retry outcome |
| --- | --- |
| `cargo test -p aq-server --locked --test it_schema migration_catalog::` | Compiled; 5 passed, 2 failed at fixture creation because `DATABASE_URL` is unset (exit 101). The query-plan assertion did not execute. |
| `cargo test -p aq-server --locked --test it_server admission_lanes::` | Passed: 3 tests, including worker reports progressing while competing request budgets are full (exit 0). |
| `cargo test -p aq-swarm --locked capacity --lib` | Passed: 8 tests, including provisionable credential availability (exit 0). |
| `cargo test -p aq-server --locked --test it_native native_offers::routed::routed_task_is_offered_on_the_level_document_of_its_class -- --exact` | Compiled; failed at fixture creation because `DATABASE_URL` is unset (exit 101). Bounded admission and zero-slot assertions did not execute. |
| `cargo fmt --all --check` | Passed, exit 0. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed, exit 0. |
| `python3 scripts/migration_catalog.py` | Passed, exit 0; latest migration 212. |
| `python3 scripts/build-budget.py` | Passed ceiling checks, exit 0: 74 integration test binaries, 114,606 server library lines. No `origin/main` comparison available. |
| `python3 scripts/renumber-migrations.py --check` | Unavailable, exit 2: no Git metadata or `origin/main`. |
