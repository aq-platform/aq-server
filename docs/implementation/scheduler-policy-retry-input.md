# PR description: scheduler retry-input diagnostics

A failed result held by delivery policy previously stopped an offer with only
`policy_retry_input_missing`. The scheduler now records `input_key`, `policy_id`,
and `policy_digest` in its typed task-offer refusal. Task work exposes the detail
alongside an attached predecessor. Project and global digests name the same input
and check, including when the project has its own supervisor.

The retry-input loader takes an optional predecessor and returns immediately for
a first attempt. Its report lookup remains scoped to the task's own attempt.
A completed blocker's retained result therefore cannot require a retry input.
The existing built-in custody check is named `aq.policy-retry-partial-result.v1`;
its digest hashes the versioned required-evidence rule. This follows the owner's
clarification and introduces no route policy.

For e2f7ae48's stated ready, zero-attempt shape, **the retry-input gate admits a
first offer; it must supply no retry input**. Other source/capacity gates remain
independent. No production task or route was accessed or changed. The supplied
source already scoped predecessor reports to the task's own attempts; the
production false refusal's exact cause was not reproduced.

Emit sites reviewed:

- `policy_retry.rs::evidence`: missing `task_context` or `evidence.original_content`.
- `policy_retry.rs::record`: missing `retained_local_integrations.plan`.
- `policy_retry.rs::active`: missing the approved retained integration plan.
- `producer/workflow.rs`: policy-held failed predecessor still needs release.

Each site now identifies its missing input. The three poll error handlers retain
the structured detail before reducing the error to the stable poll reason code.
No database migration is required.

New tests, **2 passed / 0 failed** in the final source and Nextest run:

- `native_offers::ancestry::policy_retry_input_does_not_apply_to_a_never_attempted_ready_task`: **1 passed**. A ready task has zero own attempts and one incoming blocks edge from a completed task with a retained pushed result; its offer contains no retry evidence or retry-input refusal.
- `native_offers::ancestry::policy_retry_missing_input_names_the_key_and_check_in_refusal_work_and_digest`: **1 passed**. The real owner retry releases the failed predecessor, then the test deliberately removes only the retained input. The poll refuses it and names the input/check/digest in the durable record, schema-validated task work, and rendered project/global digests.

Final checks (Cargo target and cache under `/tmp`; `DATABASE_URL` selects the
isolated test PostgreSQL):

| Exact command | Outcome |
| --- | --- |
| `/tmp/aq-nextest/cargo-nextest nextest run -p aq-server --test it_native --locked --no-fail-fast --test-threads 1 -E 'test(/^native_offers::/)'` | Exit 100: **158 passed, 3 failed**, 260 outside-filter tests skipped |
| `cargo test -p aq-server --test it_native --locked -- native_offers::ancestry::policy_retry_missing_input_names_the_key_and_check_in_refusal_work_and_digest --exact --nocapture` | Exit 0: **1 passed, 0 failed** on the final fixture |
| `cargo test -p aq-server --test it_playbook --locked -- supervisor_digest:: --test-threads=2` | Exit 0: **6 passed, 0 failed** |
| `cargo test -p aq-playbook-domain --lib --locked -- supervisor_digest::` | Exit 0: **28 passed, 0 failed** |
| `cargo test -p aq-server --lib --locked -- profiled_execution::producer::workflow::tests::` | Exit 0: **10 passed, 0 failed** |
| `cargo fmt --all --check` | Exit 0 on the final source |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 0; final recheck covers all source and fixture changes |
| `python3 scripts/migration_catalog.py` | Exit 0: 263 migrations |
| `python3 scripts/build-budget.py` | Exit 0, ceilings only: 74 test binaries; aq-server 139406 lines under 150000 |
| `python3 scripts/renumber-migrations.py --check` | Cannot compare: no Git repository or `origin/main` |

The existing scheduler set is **not fully green**. Nextest's remaining failures
were left unchanged because they are outside this task's retry-input assertions:

- `native_offers::holds::a_task_past_its_policy_max_attempts_is_held_visibly_once_and_other_work_is_offered`: `holds.rs:145`, expected one hold row, observed zero.
- `native_offers::holds::an_owner_retry_overrides_the_never_granted_bound_and_the_task_is_offered_again`: `holds.rs:951`, expected the never-granted hold, observed none.
- `native_offers::swarm_zero_limit_waits_without_claiming_task_then_same_ready_task_is_admitted`: `native_offers.rs:807`, expected observation row was absent (`RowNotFound`).

Earlier runs are retained as validation evidence, not counted as clean passes:

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_native policy_retry_ --no-run --locked` | Exit 0, compile only |
| `/tmp/aq-target/debug/deps/it_native-466f1758bce74939 policy_retry_ --test-threads=2 --nocapture` | Exit 101: 1 passed, 1 failed; fixture task ref did not match reported head, corrected |
| `/tmp/aq-target/debug/deps/it_native-466f1758bce74939 native_offers::ancestry::policy_retry_missing_input_names_the_key_and_check_in_refusal_work_and_digest --exact --nocapture` | Exit 101 on the earlier fixture: no retry-input decision; corrected to exercise missing input after the actual owner release |
| `cargo test -p aq-server --test it_native --locked -- native_offers:: --test-threads=2` | Exit 101: 156 passed, 5 failed, including the superseded negative fixture |
| `cargo test -p aq-server --test it_native --locked -- native_offers:: --test-threads=1` | Exit 101 on the final source: 155 passed, 6 failed; both new regressions passed |
| `/tmp/aq-target/debug/deps/it_native-466f1758bce74939 native_offers::ancestry::source_recovery_retries_an_expired_retain_before_exporting --exact --nocapture` | Exit 0: 1 passed, 0 failed |
| `/tmp/aq-target/debug/deps/it_native-466f1758bce74939 native_offers::holds::a_task_past_its_policy_max_attempts_is_held_visibly_once_and_other_work_is_offered --exact --nocapture` | Exit 101: 0 passed, 1 failed; same missing hold row |

The two-thread cargo run's existing failures were expired-retain fixture paging,
max-attempts hold visibility, eight-slot contention, and the swarm observation
row. The sequential cargo run failed those four plus fresh-retry status (503
instead of 422) and task-CAS status (200 instead of 409). Expired-retain paging,
fresh-retry status, eight-slot contention, and task-CAS all passed under Nextest's
per-test-process isolation. The three Nextest failures above remain unresolved;
no blanket scheduler-suite success is claimed. Initial formatting failures during
editing were corrected; the final formatting check passed.

The tests use PostgreSQL 15.19 in `/tmp`, UTF-8 databases, and synthetic Graph/Git
peers through the mounted APIs. This disposable functional-test database has
`fsync`, `synchronous_commit`, and `full_page_writes` disabled; crash durability
and live production scheduling were not tested. Feature variants and the full
workspace test suite were not run.

The retained patch decoded to zero bytes and matched its supplied SHA-256; there
was nothing to apply. This sandbox has neither `.git` nor `/aq/main`, so commit
identity, main integration, migration renumber comparison, and the main line
ratchet could not be verified. No commits, pushes, or AQ result-client submission
were performed. The runner retains the source changes and final result.
