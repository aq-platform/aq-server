# Held tasks after restart (0890c907)

The task thread identifies S8 (`a1c4e7f0-0430-4001-8000-000000000008`):
its policy hold expired at 15:04:31Z before attempt
`25746696-af68-54b7-87c1-ad3abd0667f4`. It also reports repeated
`returns_exhausted` holds on `fb0874d5-8b1a-51d8-bd8d-1af15c77a457`.
The earlier investigation in that thread found an explicit owner override
before fb0874d5's 15:04:44Z recovery; that recovery must remain allowed.

`Service::expire_hold` in `crates/aq-server/src/playbooks/triggers.rs` drives
two automatic release paths:

- `delivery_decisions::expire_hold` issues `work.return`, permitting another
  attempt. It now excludes policy, returns-exhausted and other owner-gated
  delivery decisions.
- `release_stopped` calls `profiled_execution::disposition::expire`, which
  abandons a stopped attempt and permits a new lineage with fresh budgets.
  It now excludes owner-gated task and result holds, including a recheck
  before abandonment. Explicit owner abandonment remains available.

The persisted restart watch delays expiry; it does not make a hold permanent.
Previously, expiry could return a result, create another attempt, and record a
new hold with a new start time. An unsuccessful expiry also updates
`delivery_decisions.decided_at_ms` to defer its next check. Excluding owner-gated
holds from both selection and that update prevents these automatic resets.
Repeated `work.hold` observations already preserve the first decision's timestamp
in `delivery_decisions::record`.
The reported 10–30 minute resets on `87730f89`, `c4b1d7e2`, `79c1c1da` and
`fb0874d5` match the periodic expiry → release/relaunch → new hold cycle, rather
than requiring another restart. Preserving the gate on claim release also stops
that path from replacing the original hold with a new timestamp.

`an_owner_gated_hold_survives_restarts_and_never_returns_its_task` checks short
restarts, long outages, repeated observations and multiple expiry intervals. It
asserts the original `decided_at_ms` survives every observation and sweep, no
return occurs, and explicit `work.return` still works. This is a service fixture;
it does not start a real worker process.
`hold_expiry_never_releases_a_task_under_an_owner_gated_hold` also checks that
reobserving the task preserves its current hold, including `held_at`, through
successive stopped-attempt expiry passes.

## Merge-group failure evidence

[Run 48587578808](https://github.com/aq-platform/aq-server/actions/runs/48587578808/job/149298484061)
retained artifact `distributed-recovery` (16425363484). Its `evidence.json`
records 18 passed cases, then `old-binary-current-journal-refusal` fails waiting
for a durable result. The driver log reports exit code 2 and:

```text
error: guardian unavailable; stopped writers not proven: Resource temporarily unavailable (os error 11)
```

`failure.traceback.log` locates the failure at `case_old_binary`'s initial
`stopped_result`, before building or running the historical worker. The pinned
worker candidate matches this checkout. Its `fixture.rs` guardian status query
propagates this error when neither control nor a settled-state read provides
stop proof. This evidence does not identify a hold-guard refusal. The standalone
worker archive was not modified to address this worker-side failure. Local matrix
reproduction requires Docker, which is absent in this sandbox.

## Claim release and admission (this retry)

The newer S8 evidence at 17:1xZ identifies a third path: the delivery driver
released its claim at task version 8, and attempt `d4b04b9f` followed while routing
still reported WAITING. Migration 0106's `task_holds_clear` trigger cleared every
hold on `holds_task=false`, regardless of why the task was held. Replacement
assessment then reconsidered the released task, and publication checked an
attempt's claim rather than its durable owner gate. A released or abandoned
lineage could therefore be treated as new work. `hold_observation`'s
`recovery_running` is the replacement attempt's session, not a separate recovery
owner; preventing that new attempt prevents that recovery session too.

Migration 0267 preserves owner gates on ordinary claim release and refuses new
attempt inserts under an uncleared gate. Its `task_owner_hold_reason` also reads
owner-gated delivery decisions after claim release, before a scheduling hold has
been projected. Historical `hold_expired` abandonments do not count as explicit
owner releases. Because expiry and explicit abandonment share the disposition
transaction flag, clearing an owner hold also requires a non-expiry disposition
receipt. Recorded owner overrides, fresh retry records, explicit stopped
dispositions and `work.return` remain release paths. Existing pending-question,
quarantine and new-source checks keep their assessment priority. Transient recovery
holds still clear on claim release. The shared `holds::owner_gate` check runs in replacement
assessment, offer publication, offer redelivery, and both legacy and phase grant
issuance. Immutable grant replay and stop/source/effect reconciliation remain
available. The return expiry path also checks task holds in its selection and
its final timer update, and rechecks the gate under the settlement transaction.
Stopped-attempt expiry retains its selection and locked abandonment guards.

`owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release`
reopens the production store, registers a new worker boot, polls the mounted
worker router, and asserts that policy, returns-exhausted, lineage-budget and
owner-question holds preserve their timestamp and create no replacement attempt
or session. It also checks recorded owner overrides. This uses synthetic peers,
not a real worker process. The migration regression exercises ordinary claim
release for all ten owner hold codes, insertion refusal, preserved `held_at`,
transient-hold release, and result-only gates before task-hold projection. It also
distinguishes timer abandonment and the shared transaction flag from explicit
owner dispositions and fresh retry records.

Local `AQ_RECOVERY_EVIDENCE_DIR=/tmp/aq-recovery-evidence scripts/recovery-smoke`
exited 1 because `docker` is absent. The matrix did not reach any recovery case;
there is no observed conflict between its expectations and these guards. The
previous run's guardian EAGAIN failure remains unverified here. PostgreSQL is
also absent; attempted installation failed under the sandbox's UID mapping, so
database execution and full CI cannot be claimed from this workspace.


## Local verification

The retained patch's supplied SHA-256 matched, and
`git apply --reverse --check /tmp/retained.patch` passed before editing: its
changes were already present. No patch reapplication was needed.
All Rust checks used `CARGO_TARGET_DIR=/tmp/aq-target`; logs and recovery evidence
stayed under `/tmp`.

| Command | Outcome |
| --- | --- |
| `cargo fmt --all --check` | Passed on the final source. |
| `python3 scripts/migration_catalog.py` | Passed; contiguous catalog through 261 (before this retry). |
| `python3 scripts/build-budget.py` | Passed ceiling checks: 74 test binaries, aq-server 138914 library lines against 150000. Main comparison unavailable. |
| `python3 scripts/renumber-migrations.py --check` | Unavailable: no Git repository / origin/main history. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed on final source. An earlier redundant-dereference diagnostic was corrected. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed on final source. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |
| `cargo test -p aq-machine-control --locked --lib holds::` | 6 passed. |
| `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::` | 11 passed. |
| `cargo test -p aq-server --locked --test it_native --no-run` | Compiled successfully. |
| `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release` | Compiled; failed at setup because DATABASE_URL is unset, before assertions. |
| `cargo test -p aq-server --locked --test it_profiled stopped_dispositions::` | 1 pure test passed; 9 tests failed at missing DATABASE_URL. |
| `cargo test -p aq-server --locked --test it_playbook an_owner_gated_hold_survives_restarts_and_never_returns_its_task` | Compiled; failed at missing DATABASE_URL before assertions. |
| `cargo test -p aq-server --locked --test it_schema task_holds_migration::` | Compiled; both tests failed at missing DATABASE_URL before assertions. |
| `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::` | Compiled; 2 pure tests passed, 78 failed at missing DATABASE_URL, 1 existing measurement ignored. |
| `AQ_RECOVERY_EVIDENCE_DIR=/tmp/aq-recovery-evidence scripts/recovery-smoke` | Exit 1: docker executable absent; no recovery case ran. |

Database-backed commands stopped at setup. Final compatibility refinements were
checked by workspace and recovery-feature Clippy, including the regression test
sources; their database assertions still require CI. No real worker process ran.
Full CI and the prior guardian EAGAIN failure remain unverified. Git fetch/merge,
renumbering against main and comparative line-budget checks were unavailable;
this workspace has no Git metadata and `/aq/main` is absent.

## Migration collision retry (2026-12-10)

This sandbox has no Git metadata and no `/aq/main` copy. The GitHub compare
API supplied the upstream diff from retained `8566f7e4` to owner-cited merge
`af6bc159`; `git apply --check /tmp/aq-merged-main.diff` passed, then that diff
was applied without changing its contents. The startup main `1ee8817a` ends at
migration 0260; `af6bc159` includes #671's
`0261_observation_attempt_usage.sql`. Both revisions were checked using the
GitHub contents API rather than assuming the startup main included #671.

The hold migration is now `0262_authoritative_owner_holds.sql`, its state-format
update is 262, and `aq_machine_control::holds::OWNER_HOLDS_FORMAT` is 262.
The existing renumbering module's `rewriter`, `rewrite_lines`, and `apply_changes`
functions performed these edits; its Git-dependent CLI cannot run here. The
upstream observation migration retains its original format 261. No hold-guard
semantics were changed in this retry.

Current retry checks (superseding the earlier local-verification table):

- `python3 scripts/migration_catalog.py`: passed, 262 contiguous migrations.
- `cargo fmt --all --check`: passed after upstream integration and renumbering.
- `python3 scripts/build-budget.py`: passed ceilings (74 integration binaries,
  139305 aq-server library lines); comparison to origin/main unavailable.
- `python3 scripts/renumber-migrations.py --check`: exit 2, no Git metadata.
- `AQ_RECOVERY_EVIDENCE_DIR=/tmp/aq-recovery-evidence scripts/recovery-smoke`:
  exit 1, missing `docker`; no matrix cases ran.

- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`:
  passed, 7 tests.
- `git apply --reverse --check /tmp/aq-merged-main.diff`: passed; the integrated
  upstream patch remains unchanged. All 261 upstream migration files also match
  their GitHub contents-API blob hashes for `af6bc159`.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`:
  passed.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`:
  passed.
- `cargo test -p aq-machine-control --locked --lib holds::`: 6 passed.
- `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::`:
  11 passed, including `no_held_task_is_returned_to_an_agent_across_a_restart`.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::`:
  compiled; 2 passed, 78 failed at missing `DATABASE_URL`, 1 ignored.

- `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release`:
  compiled; 1 failed at missing `DATABASE_URL`, before assertions.
- `cargo test -p aq-server --locked --test it_playbook an_owner_gated_hold_survives_restarts_and_never_returns_its_task`:
  compiled; 1 failed at missing `DATABASE_URL`, before assertions.
- `cargo test -p aq-server --locked --test it_profiled stopped_dispositions::`:
  compiled; 1 passed, 9 failed at missing `DATABASE_URL`.

- `cargo test -p aq-server --locked --test it_schema task_holds_migration::`:
  compiled; 2 failed at missing `DATABASE_URL`, before assertions.

PostgreSQL and `DATABASE_URL` remain unavailable. No commits, pushes, queue
changes, or result-client submission were made in the sandbox.

## Reserved migration retry (retained 47c64f9a)

The supplied startup main `fdab63d5` ends at migration 0261. Neither Git
metadata nor the advertised `/aq/main` snapshot exists in this sandbox.
GitHub's `main` resolved to the owner-cited `22226101413517bf2e7420063e99160ff0ef8ae9`.
The upstream diff from previously integrated `af6bc159` to that revision passed
`git apply --check /tmp/aq-main-integration.diff` and was applied unchanged.
`git apply --reverse --check /tmp/aq-main-integration.diff` then passed.
This is source integration, not a Git rebase; publication remains the runner's
responsibility. All 262 upstream migration files match that revision's Git blob
hashes. There is exactly one `0261_observation_attempt_usage.sql`, identical to
main, so it contributes no duplicate branch migration and must not be deleted
from the combined source tree.

Per the owner reservation, the renumbering script's `rewriter`, `rewrite_lines`
and `apply_changes` moved the hold migration to
`0264_authoritative_owner_holds.sql`, changed its state format to 264, and
changed `OWNER_HOLDS_FORMAT` and its comments to 264. Hold semantics and the
existing regressions are retained. Main's new
`0262_delivery_merge_queue_recoveries.sql` stays unchanged at format 262.

**Unlanded prerequisite:** main has no migration 0263, reserved for #617. No
placeholder or copy of that other task's migration was introduced. Consequently
`python3 scripts/migration_catalog.py` exits 1 with “expected migration 0263,
found 0264”. This is also the build-script failure for server checks and the
preflight failure for recovery smoke. The catalog and server checks must run
again after #617 is integrated; this tree cannot yet have green full CI.

Checks in this retry (previous sections describe earlier attempts):

| Command | Actual outcome |
| --- | --- |
| `cargo fmt --all --check` | Passed. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py` | Passed, 7 tests. |
| `python3 scripts/migration_catalog.py` | Exit 1: reserved migration 0263 absent. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: no Git metadata or origin/main. |
| `python3 scripts/build-budget.py` | Passed ceilings: 74 test binaries, aq-server 139305 library lines; origin/main comparison unavailable. |
| `cargo test -p aq-machine-control --locked --lib holds::` | Passed, 6 tests. |
| `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::` | Passed, 11 tests, including the no-return-across-restart regression. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 101: server build script rejects missing 0263. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Retry exited 101: server build script rejects missing 0263. |
| `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release` | Exit 101: server build script rejects missing 0263; no test assertion ran. |
| `AQ_RECOVERY_EVIDENCE_DIR=/tmp/aq-recovery-evidence scripts/recovery-smoke` | Exit 1 at catalog preflight; no matrix case ran. |

Rust build output and command logs are under `/tmp`; no commit, push, queue
operation or result-client submission was made. `DATABASE_URL` is unset and
Docker is absent. Database behavior, real worker restart and full CI remain
unverified in this attempt.

An initial recovery-feature Clippy invocation exited 101 on a Cargo cache-unpack
race (`quinn`'s `.cargo-ok` already existed) while moving downloads under `/tmp`.
It was retried after the cache copy finished. The project-environment delivery
suite, remaining database regressions and full CI were not rerun because server
compilation already fails on the reserved catalog gap; no database is configured.

## Prerequisite integration retry (retained 65754fb3)

The owner-cited main `fd456885915fc5822a3571b4567805a3aed676cd` includes
`0263_worker_receiver_capabilities.sql`. This supersedes the missing-prerequisite
status above: 0263 belongs to merged #611, and this task keeps 0264 for
`authoritative_owner_holds`, including its SQL state format and
`OWNER_HOLDS_FORMAT` gate. No hold semantics or migration numbers changed in
this retry.

Neither Git metadata nor `/aq/main` is present. The GitHub compare diff from
the previously integrated `22226101413517bf2e7420063e99160ff0ef8ae9` to that
exact owner-cited commit passed
`git apply --check /tmp/aq-main-integration.diff` and was applied unchanged. The reverse check
passed afterward. All eight integrated files match upstream Git blob hashes;
all 263 upstream migrations also match, leaving this task's 0264 as the sole
additional migration. The complete integration diff was reviewed. This is
source integration; the runner retains and publishes the tree. No commit,
push or queue operation was performed.

Current checks supersede the previous retry's catalog-gap failures:

- `python3 scripts/migration_catalog.py`: passed, prints 264.
- `cargo fmt --all --check`: passed.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`:
  passed, 7 tests.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py`:
  passed, 2 tests.
- `python3 scripts/build-budget.py`: passed ceilings (74 test binaries,
  139305 aq-server library lines); comparison with origin/main unavailable.
- `python3 scripts/renumber-migrations.py --check`: exit 2, no Git metadata.
- `AQ_RECOVERY_EVIDENCE_DIR=/tmp/aq-recovery-evidence scripts/recovery-smoke`:
  exit 1, Docker absent; catalog preflight passed, no recovery case ran.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
  Cargo reported 21m 50s, including its wait for the initial unit-test build;
  this local duration does not establish CI job timing. No build configuration
  or budget was changed.
- `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release`:
  compiled successfully; exit 101 at missing `DATABASE_URL`, before assertions.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`:
  passed.

- `cargo test -p aq-machine-control --locked --lib holds::`: passed, 6 tests.
- `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::`:
  passed, 11 tests, including `no_held_task_is_returned_to_an_agent_across_a_restart`.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`:
  passed.

- `cargo test -p aq-server --locked --test it_schema task_holds_migration::`:
  compiled successfully; exit 101, both tests failed at missing `DATABASE_URL`
  before database assertions.

- `cargo test -p aq-server --locked --test it_playbook an_owner_gated_hold_survives_restarts_and_never_returns_its_task`:
  compiled successfully; exit 101 at missing `DATABASE_URL`, before assertions.

- `cargo test -p aq-server --locked --test it_profiled stopped_dispositions::`:
  compiled successfully; exit 101, 1 pure test passed and 9 tests failed at
  missing `DATABASE_URL` before database assertions.

- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::`:
  compiled successfully; exit 101, 2 pure tests passed, 80 tests failed at
  missing `DATABASE_URL`, and 1 measurement test was ignored. All 80 failure
  headings have the same missing-database setup error.

Rust build output and check logs remain under `/tmp/aq-target` and `/tmp`.
Generated Python caches and downloaded registry packages were moved under
`/tmp` after checks completed; no build output remains in the worktree.
`DATABASE_URL` is unset and PostgreSQL is absent. Database behavior, a real
worker restart, and full CI still require the required CI environment.

## Merge-queue retry after #617 (2026-12-11)

Run 48675150884 tested this branch on main `cbbfc256`, which added #617's
`0264_task_attempt_recovery.sql`. The tree then contained two 0264 migrations,
and `python3 scripts/migration_catalog.py` reported "expected migration 0265,
found 0264". Main moved, so the hold migration is now
`0265_authoritative_owner_holds.sql`, with state format 265, and
`OWNER_HOLDS_FORMAT` is now 265. #617's `recovery_notice` format remains 264. The
startup integration conflict in `tests/it_playbook/playbook_host9.rs` was
resolved by keeping main's `dependencies_unmet` fake field and initializer.
Hold semantics are unchanged.

Checks (`CARGO_TARGET_DIR=/tmp/aq-target`): `migration_catalog.py` returned 265;
`cargo fmt --all --check` passed; `cargo test -p aq-machine-control --locked
--lib holds::` passed 6 tests; `cargo test --locked -p aq-server --features
research_loops --test it_schema --test it_native --test it_playbook --no-run`
compiled; `cargo clippy --workspace --all-targets --locked -- -D warnings`
passed; and `cargo clippy -p aq-server --locked --features project_environments
--test it_playbook -- -D warnings` passed. `build-budget.py` returned OK.
The research-loops migration test failed during setup because `DATABASE_URL` is
unset. Docker is absent, so `scripts/execution-smoke` could not run here.

## Checkpoint-recovery integration retry (2026-12-11)

The supplied tree contains both this task's `0265_authoritative_owner_holds.sql`
and main's `0265_checkpoint_recovery.sql`. Before editing,
`python3 scripts/migration_catalog.py` exited 1 on the duplicate 0265. This
prevents server compilation, independently of the previous feature-on job's
failure: that job's supplied URL requires sign-in to read logs, so its original
failure cannot be attributed to an assertion here.

Using the existing renumbering script's `rewriter`, `rewrite_lines` and
`apply_changes` functions moved only the unpublished hold migration to
`0266_authoritative_owner_holds.sql`. Its state-format update and
`OWNER_HOLDS_FORMAT` are now 266. The checkpoint-recovery migration stays at 265;
no hold semantics changed. The Git-dependent renumbering CLI cannot run because
this sandbox has no Git metadata; the advertised `/aq/main` copy is also absent.

Current checks supersede earlier retries' migration numbers and local results:

- `python3 scripts/migration_catalog.py`: passed, 266 contiguous migrations.
- `cargo fmt --all --check`: passed.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`:
  passed, 7 tests.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py`:
  passed, 2 tests.
- `python3 scripts/build-budget.py`: passed ceiling checks (74 integration
  binaries, 140784 aq-server library lines); no origin/main comparison available.
- `python3 scripts/renumber-migrations.py --check`: exit 2, no Git metadata.
- `cargo test -p aq-machine-control --locked --lib holds::`: passed, 6 tests.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook an_owner_gated_hold_survives_restarts_and_never_returns_its_task`:
  compiled; exit 101 at missing `DATABASE_URL`, before assertions.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release`:
  compiled; exit 101 at missing `DATABASE_URL`, before assertions.
- `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::`:
  passed, 11 tests, including `no_held_task_is_returned_to_an_agent_across_a_restart`.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`:
  passed.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`:
  passed.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::`:
  compiled; 2 passed, 85 failed at missing `DATABASE_URL`, 1 ignored.

All Rust build artifacts and check logs are under `/tmp`. No database-backed
restart assertion or real worker process was exercised, and full CI remains
unverified. No commit, push, queue operation or result-client submission was made.
The final diff was reviewed: only the hold migration's filename/format, its Rust
format gate and comments, and this investigation note changed in this retry.

## Supplied-tree verification and supervisor dequeue (2026-12-11)

The supplied tree retains migration 0266 and the policy/budget restart guards
identified above for S8 and fb0874d5. Neither Git metadata nor `/aq/main` is
present here, despite the startup description; no upstream integration was
attempted. The original fb0874d5 owner-override account above comes from the
prior investigation, while the pinned assignment reports no retry. This
sandbox has not independently reconciled those historical accounts.

The newer bd9a1c5e evidence names a concrete remaining path: a supervisor
dequeue left a `not_mergeable` hold, and `hold_expiry` launched attempt
9400b28b-90c7-51b4-9a4e-de45e5dd5861. The retained timer allowlist excluded
neither the newer `supervisor_dequeued` reason nor legacy dequeue completions.
Both delivery return expiry and stopped-attempt abandonment could therefore
release the task. The retained admission function also omitted those result
gates after claim release.

The owner-gated reasons now include `supervisor_dequeued` and
`delivery_result_not_deliverable`. The supplied tree documents the latter in
`delivery_decisions/deliverable.rs` as awaiting the supervisor, but it was
missing from the retained timer exclusions. A shared SQL
predicate recognizes legacy `not_mergeable` decisions only when a merge
operation for that same task and result records `pull_request_intervention`
as `dequeue`. Ordinary merge-readiness holds and dequeues of other reports
keep their existing behavior. Delivery expiry selection, deferred timer
updates, and the locked stopped-disposition recheck use the predicate.
Migration 0266 applies the same predicate to the durable result gate, covering
replacement assessment, offer publication/redelivery and both grant paths
through their existing `owner_gate` checks. Explicit release receipts and
retry overrides retain their existing admission rules.

The service restart regression now includes current and legacy supervisor
holds through repeated restarts and expiry intervals, then explicit
`work.return`. The migration regression checks both gates, new-attempt
refusal, ordinary merge-readiness holds, and an unrelated result's dequeue.
The retained native-router regression covers server store reopen and worker
boot registration. These fixtures do not run a real worker process.

Checks for this supplied-tree verification (superseding prior retry results):

| Exact command | Observed outcome |
| --- | --- |
| `cargo fmt --all --check` | Passed after the final Rust edits. |
| `python3 scripts/migration_catalog.py` | Passed, 266 contiguous migrations. |
| `python3 scripts/build-budget.py` | Passed ceilings: 74 integration binaries; aq-server 140784 library lines. No main comparison. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: no Git metadata / origin/main. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py` | Passed, 2 tests. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py` | Passed, 7 tests. |
| `cargo test -p aq-machine-control --locked --lib holds::` | Passed, 6 tests. |
| `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::` | Passed, 11 tests, including hold classification and the database-free restart cutoff test. |
| `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release` | Compiled; exit 101, 1 failed at missing `DATABASE_URL` before hold assertions. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed on the final Rust source. |
| `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::` | Compiled; exit 101: 2 passed, 85 failed at missing `DATABASE_URL`, 1 ignored. The expanded restart regression failed at setup before assertions. |
| `cargo test -p aq-server --locked --test it_schema task_holds_migration::` | Compiled; exit 101: both tests failed at missing `DATABASE_URL`, before assertions. |
| `cargo test -p aq-server --locked --test it_profiled stopped_dispositions::` | Compiled; exit 101: 1 pure test passed, 9 failed at missing `DATABASE_URL`. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |

All four database-backed command logs were checked: their 97 panics match
97 missing-`DATABASE_URL` setup errors; no database assertion ran. In addition
to the 17 unit tests, three pure integration tests passed, and one existing
measurement was ignored. Full CI, a real worker restart and recovery smoke
remain unrun here; PostgreSQL and Docker are absent. Git fetch/merge, migration
renumbering against main and the comparative line budget remain unavailable.
The source implementation is complete, with database behavior left to CI.

Rust build output and logs stayed under `/tmp/aq-target` and `/tmp`. Initial
checks used Cargo's default registry cache; later checks used
`CARGO_HOME=/tmp/aq-cargo-home`, which caused a dependency recheck. The generated
Python bytecode cache was removed from the worktree. No commit, push, queue
operation or result-client submission was made. The final source diff was
reviewed; the six changed files are the domain hold guards, stopped-disposition
guards, migration 0266, the migration and restart regressions, and this note.

## Foundation smoke attestation retry (2026-12-11)

The latest failed required check is now attributable to this task's migration.
The public Actions API for job `149786927403` (run `48726984224`) identifies
`scripts/smoke` as the failed step. Its retained `foundation-compatibility`
artifact (`16493936655`, downloaded through nightly.link) contains
`start-server.log`, `stack-logs.log` and `evidence.json`. The server repeatedly
refuses startup with `settlement39 schema, bounds or retained owner joins
inconsistent`; the fixture exits at `start-server`, before worker reconnect or
hold assertions. The evidence and downloads stayed under `/tmp`.

`settlement39_catalog.sql` includes functions called by triggers on
`execution_attempts`. `aq_history_caps::catalog_matches` adds the expected
`task_holds_clear` definition, but its helper always read migration 0106.
Migration 0266 replaces that function to preserve the owner gates described
above for S8 and fb0874d5, so the composed schema attestation rejected the new
hold guard even on a fresh database. This explains the supplied smoke failure;
it is distinct from the earlier guardian EAGAIN failure.

The helper now accepts the supported format and reads migration 0266 from that
format onward, keeping migration 0106 for older readers. Trigger metadata and
exact function-body comparison remain enforced. A database-free regression
checks formats 106, 265, 266 and 267, accepts the matching catalog, and rejects
both the other migration's body and altered body/security metadata. Existing
restart and worker reconnect regressions and hold admission semantics remain
unchanged.

Checks for this retry use `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo-home`. These results supersede the earlier local tables:

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-history-caps --locked --lib` | Passed, 6 tests, including the new attestation boundary/drift regression. |
| `cargo test -p aq-machine-control --locked --lib holds::` | Passed, 6 tests. |
| `cargo test -p aq-playbook-domain --locked --lib delivery_decisions::` | Passed, 11 tests. |
| `cargo fmt --all --check` | Passed. |
| `python3 scripts/migration_catalog.py` | Passed, 266 contiguous migrations. |
| `python3 scripts/build-budget.py` | Passed ceiling checks: 74 integration binaries, aq-server 140832 library lines. No main comparison. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py` | Passed, 2 tests. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py` | Passed, 7 tests. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: no Git repository / origin/main history. |
| `AQ_SMOKE_EVIDENCE_DIR=/tmp/aq-smoke-local scripts/smoke` | Exit 1: fixture snapshot fails at `git rev-parse HEAD`; no container or case started. Docker is also absent. |
| `cargo test -p aq-server --locked --test it_native owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release` | Compiled; exit 101, one test failed during setup at `test_support.rs:233`: `DATABASE_URL` is unset. No hold assertion ran. |
| `cargo test -p aq-server --locked --test it_schema task_holds_migration::` | Compiled; exit 101, both tests failed during setup because `DATABASE_URL` is unset. No migration assertion ran. |
| `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::` | Compiled; exit 101: 2 pure tests passed, 85 tests failed at missing `DATABASE_URL`, 1 existing measurement ignored. All 85 panics match missing-database setup errors. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed on final Rust source. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed on final Rust source. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |

The 88 database-test panics across the native, schema and delivery commands all
match missing-`DATABASE_URL` setup errors. No database-backed hold assertion or
real worker process ran. Two pure delivery integration tests passed; one
existing measurement was ignored. Full CI, container smoke and runtime restart
behavior remain unverified here. Git fetch/merge and migration renumbering
against main remain unavailable: neither Git metadata nor `/aq/main` exists.
The downloaded CI artifact identifies the startup attestation mismatch; local
unit coverage verifies the version boundary and continued drift rejection,
without claiming a container-level reproduction.

Only `crates/aq-history-caps/src/lib.rs` and this investigation note changed in
this retry. The source diff was reviewed. No migration, hold-release policy,
worker archive, build budget, commit, push or external delivery state changed.
Build output, registry downloads and check logs remain under `/tmp`; no result
client was invoked.

## Feature-on merge-group repair (2026-12-11, retained 51640a61)

The supplied tree lacked owner-cited main `d7eee063fed81eee98bf85fc2ee544b5a785a1b6`
(#678); its first parent is the advertised startup main `2dbd3ac7`. With no Git
metadata or `/aq/main`, the public commit diff was checked with
`git apply --check /tmp/aq-678.diff`, applied unchanged, and verified with
`git apply --reverse --check /tmp/aq-678.diff`. Six files match that commit's
Git blob hashes exactly; `aq-machine-control/src/holds.rs` also retains this
task's authoritative hold guards. This is source integration, not a Git rebase.
Migration `0266_authoritative_owner_holds.sql` and its format remain unchanged.

The previously failing test was reproduced against PostgreSQL 15.19 with
`project_environments` enabled. Its backtrace reaches `held_and_watched`'s
initial `work.hold`, before the restart assertions: the pinned Host10 catalog
rejects internal reason `supervisor_dequeued`. `delivery_result_not_deliverable`
is likewise outside that command's reason enumeration. Reusing those reasons
for explicit `work.return` was also invalid. The observed failure is a fixture
contract error; it does not establish a conflict in #678's publication waits.

The regression now establishes a valid policy hold, seeds the internal decision
reason as settlement/dequeue paths do, and uses valid policy commands to
reobserve and explicitly release it. It additionally covers `actorless_lineage`
and `owner_draft`. Every reason must retain its original decision and timestamp
through short restarts, long outages and repeated expiry intervals; only the
explicit return may settle it. The existing native reconnect regression checks
that no replacement attempt/session appears. #678's queued-publication and
unreachable-publication waits remain intact alongside the owner hold guards.

Running the native reconnect regression against the database exposed another
fixture defect: it registered a new boot but retained the old boot's capability
inventory, so the mounted poll correctly returned 409 before checking grants.
It now publishes the fixture inventory for the new boot before polling, and
waits for asynchronous offer assembly before asserting that the original hold
and sole attempt remain. No production inventory check was relaxed.

The same focused run passed the reconnect and all ten stopped-disposition tests,
then exposed invalid metadata in this task's migration fixture: a synthetic
`returned` decision omitted the `update_from_main` value required since migration
0144. The fixture now sets it to false on return and clears it on each subsequent
synthetic hold. The database constraints and migration 0266 remain unchanged.

For this retry PostgreSQL packages and nextest were downloaded and extracted
under `/tmp`. The sandbox cannot switch Unix users; only the local PostgreSQL
processes use a temporary UID/stat shim to initialize and operate their private
cluster. Tests connect to loopback port 55432 without that shim. Database data,
Cargo output, registry downloads and all check logs remain under `/tmp`.

Current verification supersedes the earlier attempts' database-unavailable
results. Rust commands used `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo-home`; database commands used
`DATABASE_URL=postgresql://postgres@127.0.0.1:55432/postgres`. Nextest was on
`PATH` from `/tmp/aq-tools`. Its relative JUnit output was moved from the
worktree to `/tmp/aq-nextest-worktree-output` after all runs finished.

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-server --locked --features project_environments --test it_playbook an_owner_gated_hold_survives_restarts_and_never_returns_its_task` | Final run: 1 passed. Initially failed without DATABASE_URL; with PostgreSQL, reproduced the invalid catalog reason before repair. |
| `cargo nextest run -p aq-server --locked --profile ci --features project_environments --test it_playbook` | 386 passed (1 slow), 9 existing skips. Includes the named hold-survival regression. |
| `cargo nextest run -p aq-server --locked --no-fail-fast --features project_environments --test it_schema -E 'test(/^task_holds_migration::/)'` | Final run: 2 passed, 118 filtered out. Includes all owner hold codes, claim release, attempt-insert refusal and explicit release. |
| `cargo nextest run -p aq-server --locked --no-fail-fast --profile ci --features recovery-test-support --test it_server -E 'test(/^execution::/) \| test(/^readiness::/)'` | 37 passed, 159 filtered out. |
| `cargo test -p aq-history-caps -p aq-machine-control -p aq-playbook-domain --locked --lib` | 147 passed: 6 history, 32 machine-control, 109 domain tests. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. Later fixture edits were checked by the focused native/schema commands below. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |
| `cargo clippy -p aq-server --locked --features project_environments --test it_native -- -D warnings` | Passed on the corrected reconnect fixture. |
| `cargo clippy -p aq-server --locked --features project_environments --test it_schema -- -D warnings` | Passed on the corrected migration fixture. |
| `cargo fmt --all --check` | Passed on final Rust source. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/migration_catalog.py` | Passed, 266 contiguous migrations. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/build-budget.py` | Passed ceilings: 74 binaries; aq-server 140859 library lines, aq-delivery 34131. No origin/main comparison. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py` | 2 passed. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py` | 7 passed. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: no Git metadata / origin/main. |
| `git apply --reverse --check /tmp/aq-678.diff` | Passed; upstream integration remains unchanged. Migration 0266 also matches retained 51640a61's Git blob hash. |

The exact CI project-environments filter ran locally against PostgreSQL:

```sh
cargo nextest run --locked --profile ci -p aq-server --features project_environments --test it_playbook --test it_access --test it_native --test it_profiled -E 'test(/^playbook_host9::delivery::/) | test(/^playbook_delivery_document::/) | test(/^repository_onboarding::/) | test(/^playbook_environments::/) | test(/^playbook_host9::environments::/) | test(/^worker_environments::/) | test(/^agent_access::environment_try::/) | test(/^native_offers::environments::/) | test(/^granted_closure::attested::/) | test(/::successor_needs_requires_an_exact_quiescent_predecessor$/) | test(/^profiled_results::auto_settlement56::playbook::/)'
```

Result: **254 passed**, 1328 filtered out. This includes the repaired
`an_owner_gated_hold_survives_restarts_and_never_returns_its_task` and #678's
three publication-claim regressions (`a_queued_redispatch_keeps_the_claim_until_its_publication_dispatches`,
`a_queued_redispatch_that_cannot_be_carried_is_refused_with_a_typed_reason`,
`an_unreachable_publication_keeps_the_claim_with_a_typed_wait_and_is_not_held_actorless`).

The additional hold regressions ran with:

```sh
cargo nextest run -p aq-server --locked --no-fail-fast --features project_environments --test it_native --test it_schema --test it_profiled -E 'test(owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release) | test(/^task_holds_migration::/) | test(/^stopped_dispositions::/)'
```

Result before the migration-fixture repair: **12 passed**, 1 failed, 1002
filtered out. The reconnect test and all ten stopped-disposition tests passed;
the failure was the constraint violation described above. Both schema tests
then passed with the final focused command in the table. The first invocation
of this combined filter omitted `--no-fail-fast`, exposed the stale-inventory
fixture, and ended with 2 passed, 1 failed and 10 selected tests unrun.

The final diffs were reviewed. This retry integrates #678, repairs three existing
regression fixtures, expands the playbook hold cases, and records evidence here.
It does not change migration 0266, the production hold guards or the build budget.
No commit, push, queue mutation or result-client submission was performed.
Full CI and Docker smoke were not run; Git rebase and comparative main checks
remain unavailable. PostgreSQL 15.19 and synthetic worker peers were used, not
a physical worker restart. Local run times do not establish CI job timings.

## Required-check and integration repair (2026-12-11, retained 53ef8760)

The supplied CI result for run 48821912967 names
`native_offers::holds::hold_records_race_free_and_post_their_stored_comment_once`.
Its last phase inserted an attempt while `lineage_retry_budget_exhausted` was
still active, expecting the insert to clear that hold. That expectation conflicts
with this task's authoritative hold trigger: insertion must fail with SQLSTATE
23514 until an explicit release is recorded. This is the same admission boundary
that prevents the S8 and fb0874d5 relaunch paths described above.

The test now first asserts that an unauthorized insert fails, leaves the attempt
count unchanged and preserves the visible hold. It records an explicit owner
retry through `holds::record_override`, checks the stored authorization and
`owner_override` clearance, then admits the next synthetic attempt. The original
concurrent comment/replay and stale-attempt-count assertions remain; a fresh
hold against the new count still produces its own comment. Production hold
semantics were not relaxed to satisfy the old fixture.

The integrated tree also supplied `0266_playbook_source_children.sql`, so the
owner-hold migration is now `0267_authoritative_owner_holds.sql`, with format
267 in its SQL and both machine-control and history-attestation boundaries.
The attestation's boundary regression derives its versions from that constant.
`task_holds_migration.rs` has no hard-coded migration number or filename to
rewrite. Earlier sections' 0266 references describe prior retained revisions.
The two supplied delivery conflicts keep main's `split_part(answer_note, ':', 1)`
matching, preserving recognition of publication refusal notes with extra detail.

This workspace has neither Git metadata nor the advertised `/aq/main` copy, so
this repairs the supplied integrated files rather than performing a Git rebase.
The migration catalog verifies unique contiguous numbers locally; comparison
against live main remains a delivery check. Build output, downloads, logs and
the PostgreSQL 15.19 cluster are under `/tmp`. As in the earlier attempt,
PostgreSQL alone uses a temporary UID/stat shim because the sandbox cannot
switch Unix users. Tests connect normally over loopback without the shim.

Checks for this repair use `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo-home`; database checks use
`DATABASE_URL=postgresql://postgres@127.0.0.1:55432/postgres`, and nextest is on
`PATH` from `/tmp/aq-tools`. These results supersede the earlier local results.

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-history-caps -p aq-machine-control -p aq-playbook-domain --locked --lib` | Passed: 6 + 32 + 109 = 147 tests. |
| `cargo test -p aq-server --locked --test it_native native_offers::holds::` | Passed: all 23 tests, including the supplied CI failure and restart/reconnect regression; 400 filtered out. |
| `cargo nextest run -p aq-server --locked --no-fail-fast --test it_schema -E 'test(/^task_holds_migration::/)'` | Passed: 2 tests, 118 filtered out. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo fmt --all --check` | Initial run reported formatting in the added assertions; passed after `cargo fmt --all`. |
| `python3 scripts/migration_catalog.py` | Passed: 267 contiguous migrations. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py` | Passed: 2 tests. |
| `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py` | Passed: 7 tests. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: no Git metadata / origin/main. Migration collision repaired against the supplied integrated tree. |
| `python3 scripts/build-budget.py` | Passed ceilings: 74 binaries; aq-server 141315 library lines; aq-delivery 34328. No origin/main comparison. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |

The current CI delivery/environment filter ran exactly as follows:

```sh
cargo nextest run --locked --profile ci -p aq-server --features project_environments --test it_playbook --test it_access --test it_native --test it_profiled -E 'test(/^playbook_host9::delivery::/) | test(/^playbook_delivery_document::/) | test(/^repository_onboarding::/) | test(/^playbook_environments::/) | test(/^playbook_host9::environments::/) | test(/^worker_environments::/) | test(/^agent_access::environment_try::/) | test(=agent_route_grants::route_contracts_publish_the_grant_each_route_checks) | test(/^native_offers::environments::/) | test(=native_offers::handoff::workspace_service_falls_back_then_resumes_with_provider_under_the_same_pinned_role) | test(=native_offers::handoff::workspace_requests::unavailable_service_request_is_refused_without_recording_or_checkpointing) | test(/^granted_closure::attested::/) | test(/::successor_needs_requires_an_exact_quiescent_predecessor$/) | test(/^profiled_results::auto_settlement56::playbook::/)'
```

Result: **261 passed**, 1329 filtered out. This includes
`an_owner_gated_hold_survives_restarts_and_never_returns_its_task` and the three
publication-claim regressions named in the previous repair section. In
particular, the resolved publication-note matching conflicts retain queued and
unreachable publication waits, and held results still need an explicit owner
retry before replacement.

The recovery-feature CI filter also ran:

```sh
cargo nextest run -p aq-server --locked --no-fail-fast --profile ci --features recovery-test-support --test it_server -E 'test(/^execution::/) | test(/^readiness::/)'
```

Result: **37 passed**, 159 filtered out. All check processes completed and their
exit statuses were read. The Rust diff and this final evidence section were
reviewed. Generated nextest JUnit/store files were moved from the worktree to
`/tmp/aq-nextest-output-after-repair` after the runs completed.

This completes the scoped source repair; full CI, Docker smoke and a physical
worker-process restart were not run here. The restart/reconnect evidence uses
production store reopening and mounted routes with synthetic worker peers.
There is no live-main/Git comparison, Git merge/rebase, commit, push, PR/queue
mutation or result-client submission. The runner retains the source and submits
the final response; no external task completion is claimed.
