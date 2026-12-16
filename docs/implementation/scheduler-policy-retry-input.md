# Scheduler retry-input diagnostics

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
first offer; it needs no retry input**. Other admission gates remain independent.
No production task or route was accessed or changed. Current main already scopes
predecessor reports to the task's own attempts and skips the loader for a first
attempt; the historical production false refusal is not established by that
source. The regression exercises the completed-blocker shape through actual poll
and offer assembly using the existing built-in custody check.

## Integration and emit sites

The offline Git source contains both `dd4627e6a5806516102f0597b4743ffad2db6f73`
and `c60b71a453c47b3648c424e688a602dee06083e9`. The retained ten-file patch
was reconciled with current main `ec2f4a7e854379950d935d76fd1daf8e896ed8a2`
from `/aq/main`. All five merge conflicts were resolved, preserving main's retry
approval pin, content/scope validation, reapproval behavior, and fixture Graph
mutations. No remote history was overwritten. No database migration is needed.

The three previously failing hold/observation tests now wait for the fixture's
`assembled()` helper before reading assembly-owned records. Poll can return an
empty page after 750 ms while assembly continues. The expected hold rows, retry
behavior and swarm observations are unchanged; no assertion was removed or
weakened. These are the only changes beyond the retained ten-file patch.

Emit sites reviewed:

- `policy_retry.rs::evidence`: missing `task_context` or `evidence.original_content`.
- `policy_retry.rs::record`: missing `retained_local_integrations.plan`.
- `policy_retry.rs::active`: missing the approved retained integration plan.
- `producer/workflow.rs`: policy-held failed predecessor still needs release.

Each site identifies its missing input. The three poll error handlers persist
structured detail before reducing the error to the stable poll reason code.

## Regression tests

- `native_offers::ancestry::policy_retry_input_does_not_apply_to_a_never_attempted_ready_task`: ready task, zero own attempts, one incoming blocks edge from a completed task with a retained pushed result. Poll must offer it without retry evidence or a retry-input refusal.
- `native_offers::ancestry::policy_retry_missing_input_names_the_key_and_check_in_refusal_work_and_digest`: real owner retry releases the failed predecessor, then only the retained input is removed. Poll must refuse it, naming the input/check/digest in the durable record, schema-validated task work, and rendered project/global digests.

Both new tests passed: **2 passed, 0 failed** (**1 passed, 0 failed per test**)
in the scheduler run below.

## Integration verification

The integration branch preserves the original checkpoint as a merge parent.
It includes protected main through 0ed207a03 and initializes the worker boot
field in the feature-enabled test fixture. The typed refusal codes now live
with the refusal record. The report query remains scoped to the same task
and predecessor. No retry authority or policy limits changed.

All 70 selected worker offer tests passed with project environments,
provider records, scoped playbooks and full supervisor access enabled.
This covers the ancestry and hold modules plus the zero-concurrency case,
including both new regressions and all three earlier failures. The migration
check against Git found zero new migrations. The server build budget and
schema syntax checks passed.

## Original sandbox validation

The following notes describe the earlier run before integration. Paths
and tool availability refer to that sandbox.


This attempt uses PostgreSQL 17.12 at the supplied `DATABASE_URL`. Targets,
toolchain, downloads and logs are under `/tmp`; the sandbox supplied
`CARGO_INCREMENTAL=0`, which was kept consistent within each target directory.
The command environment adds `/tmp/aq-cargo/bin`, `/tmp/aq-nextest` and
`/tmp/aq-bin` to `PATH`, sets `RUSTUP_HOME=/tmp/aq-rustup`,
`CARGO_HOME=/tmp/aq-cargo`, `CARGO_TARGET_DIR=/tmp/aq-target`, and limits new
builds to `CARGO_BUILD_JOBS=2`. The baseline has its own
`CARGO_TARGET_DIR=/tmp/aq-baseline-target`.

| Exact command | This attempt's result |
| --- | --- |
| `cargo nextest run -p aq-server --test it_native --locked --no-fail-fast --test-threads 1 -E 'test(/^native_offers::/)'` | Exit 0: **185 passed, 0 failed**, 270 outside-filter tests skipped. Each new regression above passed once; all three previously failing tests below passed. |
| `cargo test -p aq-playbook-domain --lib --locked -- supervisor_digest::` | Exit 0: **28 passed, 0 failed**, 87 filtered out. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 0: no warnings. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Exit 0: no warnings. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Exit 0: no warnings. |
| `cargo fmt --all --check` | Exit 0. |
| `python3 -m json.tool protocol/human-graph/v1/schema.json` | Exit 0. |
| `python3 scripts/migration_catalog.py` | Exit 0: 297 migrations. |
| `python3 scripts/build-budget.py` | Exit 0, ceilings only: 74 test binaries; aq-server 149734 lines under 150000. `build-budget.toml` unchanged. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: no workspace Git repository or `origin/main`; no migrations were changed versus `/aq/main`. |

### Baseline comparison

The original three tests remain unchanged in `/tmp/aq-baseline`:

- `native_offers::holds::a_task_past_its_policy_max_attempts_is_held_visibly_once_and_other_work_is_offered`
- `native_offers::holds::an_owner_retry_overrides_the_never_granted_bound_and_the_task_is_offered_again`
- `native_offers::swarm_zero_limit_waits_without_claiming_task_then_same_ready_task_is_admitted`

Only the first-attempt regression and its fixture support were transplanted into
the baseline ancestry tests; main's production code is unchanged. This separates
historical production evidence from what the current source actually does.
The exact baseline command, run from `/tmp/aq-baseline` with its separate target:

```sh
cargo nextest run -p aq-server --test it_native --locked --no-fail-fast --test-threads 1 -E 'test(=native_offers::ancestry::policy_retry_input_does_not_apply_to_a_never_attempted_ready_task) | test(=native_offers::holds::a_task_past_its_policy_max_attempts_is_held_visibly_once_and_other_work_is_offered) | test(=native_offers::holds::an_owner_retry_overrides_the_never_granted_bound_and_the_task_is_offered_again) | test(=native_offers::swarm_zero_limit_waits_without_claiming_task_then_same_ready_task_is_admitted)'
```

Exit 0: **4 passed, 0 failed**, 450 outside-filter tests skipped. The
first-attempt regression passed on unchanged main production code. Thus this
sandbox does **not** reproduce the historical first-attempt refusal; the loader
change makes the existing first-attempt exclusion explicit at the refusal source.
The original three tests also passed on main here, so the earlier PostgreSQL 15
failures were not reproduced in this PostgreSQL 17 run. The fixture documents
the asynchronous poll race; the added waits preserve every assertion and ensure
observations are read only after assembly finishes. All three pass in the
185-test patched run as well. No remaining scheduler failure is being accepted.

All listed test and lint runs completed successfully, except the Git-dependent
migration comparison that this workspace cannot perform. `git diff --no-index
--check /aq/main /aq/work` emitted no whitespace diagnostics (exit 1 indicates
the compared trees differ), and all five conflicted paths contain no remaining
merge markers. The complete diff was read before handoff.

### Limits

The live production task and route were neither read nor changed. The exact
cause of its historical first-attempt refusal remains unknown; it was not
reproduced on current main. No new route-authored policy was added. The test
peers are synthetic Graph/Git services around the real mounted poll, offer,
owner-retry and task-work paths. The full workspace test suite, feature-on test
suites, live production scheduling, and CodeScene were not run. The three
Clippy configurations above did run. The workspace has no `.git`, remote, or
`origin/main`, so fetch/merge publication and Git-based migration comparison
were not performed locally; AQ handles publication. The main snapshot and
retained commit ancestry were available and checked. No migration or
`build-budget.toml` change was made.

### Earlier checks during this attempt

Initial `cargo test -p aq-server --test it_native --locked --no-run` attempts
failed because the sandbox had no C compiler; after installing the toolchain,
one test compile failed on a missing `assembled` import introduced during the
three-test synchronization fix. The import was corrected before the successful
185-test run. A simultaneous baseline compile was terminated to avoid exceeding
the sandbox's 6 GiB memory limit and resumed with its own target afterward.
No test was stopped because it was slow, and these incomplete builds are not
counted as passes.
