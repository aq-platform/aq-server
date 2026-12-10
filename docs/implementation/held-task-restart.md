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

Migration 0262 preserves owner gates on ordinary claim release and refuses new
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
