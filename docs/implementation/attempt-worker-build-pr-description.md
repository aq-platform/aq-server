Project supervisors can inspect a task's worker build through `attempt.show`
(`params: {"attempt_id":"<uuid>"}`) and `task.work`
(`params: {"project_id":"<uuid>","task_id":"<uuid>"}`). Both reuse their existing
project authorization. `worker.list` and `dashboard.swarm` retain their existing
owner/global-supervisor access and responses.

This implements design (a). A database trigger captures the node's registered
`worker_version` when an attempt is offered, for both native/profiled and legacy
attempt inserts. `worker_build.worker_commit` is the version's hexadecimal
8–40 character suffix after `+`; it may be an abbreviated commit. Builds without
that suffix report a null commit. The snapshot cannot change after insertion,
including when a heartbeat or upgrade changes the node's current registration.
Startup attests the new column, trigger and function, including rejection of a
disabled capture guard. It identifies the build registered at offer time, not proof that the offered
attempt started. Historical attempts report null build evidence: backfilling
from a current node registration would invent evidence.

The response adds only the build version and commit plus the attempt's node ID;
no node storage, credentials or host details are read. `task.work` exposes the
snapshot on `execution.worker_build`; task history exposes the same snapshot on
each attempt. The command descriptions and human-graph response schema document
these fields. Project B cannot inspect project A's attempt or task work, even
when it knows the IDs.

Regression tests in `human_work::worker_build`:

- `project_supervisor_reads_immutable_attempt_build_and_foreign_project_is_refused`
  checks scoped/global reads, node upgrade immutability, refused snapshot edits,
  work/history schema validation and cross-project refusal.
- `unversioned_worker_captures_version_without_inventing_a_commit` checks a
  registration without a commit suffix.
- `migration_keeps_historical_build_unknown_and_captures_new_attempts` checks an
  actual PostgreSQL migration with existing attempts, subsequent inserts and
  attestation of the capture guard.

The existing `supervisor_turns::owner::project_supervisor_is_refused_outside_its_project`
test is extended, and
`supervisor_turns::owner::supervisor_reads_swarm_and_supervisor_list_through_the_owner_mount`
also reads `worker.list`.

Recovery-check rework
--------------------

The failed `daemon-restart` case compared the cancellation response (legacy
authority state) to the inspection response (authority plus `node_id` and
`worker_build`). This PR added those inspection fields; cancellation and the
persisted authority were unchanged. The fixture now inspects immediately after
cancellation and compares that complete response with inspection after restart.
It still compares every authority, directive, grant and build field. Both
responses are saved before the assertion so a failure retains its evidence.

`scripts/test-recovery-smoke.py` exercises the actual case with simulated Docker
boundaries. `DaemonRestartTest.test_restart_compares_inspection_including_build_evidence`
fails against the original task's fixture with the exact hosted assertion and
passes with the fix.
`DaemonRestartTest.test_restart_still_rejects_authority_grant_or_build_changes`
rejects cancellation changes, grant extension, version changes and commit
changes. These two tests run in the fast CI gate. The PostgreSQL regression
`execution::cancelled_attempt_inspection_preserves_authority_and_build_after_store_reload`
checks the legacy cancellation/inspection response difference, reloads the
store and router, and checks complete inspection equality and unchanged stored
authority. This is a store reload test, not a substitute for real process recovery.

Latest fetched main is `d6a78e9da0b90bfeb713010d0027b0c5cbaa971b`.
It merged cleanly in the temporary checkout and AQ recorded the complete merged
tree as `2390046fa32b4270e811b617bed544efc9218973` with `merge: main`.
Both workflow additions are preserved: this PR's recovery comparison tests and
main's two-worker recovery checks. No conflicts or unresolved paths.
Migration 0342 remains provisional until AQ delivery. Publication and hosted
checks remain with AQ; this sandbox has no `aq` CLI or Docker executable.
`scripts/recovery-smoke --case daemon-restart` cannot start on either current
main or this tree because Docker is missing. The real recovery matrix must
pass in hosted CI before delivery.

Rework sandbox checks use PostgreSQL 17.12, `CARGO_HOME=/tmp/aq-cargo`,
`CARGO_TARGET_DIR=/tmp/aq-target`, `CARGO_INCREMENTAL=1` and
`CARGO_BUILD_JOBS=1`. The initial ordinary server test build was killed by the
6 GiB cgroup memory limit before running tests (SIGKILL, confirmed by
`memory.events`'s `oom_kill` counter). Other checks were interrupted to retry
with a local `/tmp/aq-low-memory.toml` configuration, without changing repository
profiles:

```toml
[profile.dev.package.aq-server]
debug = 0
codegen-units = 512
[profile.test.package.aq-server]
debug = 0
codegen-units = 512
```

The SDK's shell launcher also strips hyphenated environment names, including
Cargo's `CARGO_BIN_EXE_aq-server`; two initial `it_server` compilations failed
in existing CLI/readiness/update tests before executing tests. Selecting the
binary explicitly did not fix that environment loss. Subsequent commands use
`RUSTC=/opt/aq-rust/sdk/opt/rust/bin/rustc` and
`RUSTDOC=/opt/aq-rust/sdk/opt/rust/bin/rustdoc` to invoke the installed compiler
directly and preserve Cargo's automatic binary path. No CLI tests were changed.

Completed rework checks (this attempt):

- `python3 scripts/test-recovery-smoke.py`: 2 passed, 0 failed, 0 skipped;
  the negative test includes four changed-field subcases.
- `cargo test --config /tmp/aq-low-memory.toml -p aq-human-work -p aq-command-registry --features aq-command-registry/supervisor_full_access`:
  94 human-work and 58 registry tests passed, 0 failed, 0 ignored; both doctest
  suites passed with 0 tests.
- `cargo test --config /tmp/aq-low-memory.toml -p aq-server --features recovery-test-support --test it_dashboard --test it_server -- human_work:: supervisor_turns::owner:: dashboard_swarm:: execution:: readiness::`:
  repeated after merging current main; 137 dashboard and 39 execution/readiness
  tests passed, 0 failed, 0 ignored (274 and 182 filtered out respectively).
  Includes all three worker-build regressions, the updated existing refusal
  test, unchanged owner/global inventory and swarm tests, the new store-reload
  regression and all six readiness tests with real CLI/listener probes.
- `cargo clippy --config /tmp/aq-low-memory.toml -p aq-server -p aq-human-work -p aq-command-registry --features aq-server/recovery-test-support --lib --test it_dashboard --test it_server -- -D warnings`:
  passed, no warnings.
- `cargo fmt --all --check`: passed.
- `python3 scripts/check-test-targets.py`: passed.
- `python3 scripts/migration_catalog.py`: passed (342).
- `python3 scripts/renumber-migrations.py --root /tmp/aq-integration --check`:
  passed; 0342 follows main's 0341 without renumbering. The temporary checkout
  contains the recorded main merge; its migration files match the working tree.
- Post-merge workflow checks: `python3 scripts/test-ci-scope.py` passed 6 tests;
  `python3 scripts/test-handoff-smoke.py` passed 31 tests, with no failures or
  skipped tests.
- `python3 scripts/test-checkpoint-runtime.py`: 27 passed, 1 failed, 0 skipped.
  The existing `Inputs.test_product_stages_only_add_native_source_verification`
  compares with the frozen startup `/aq/main`, whose Dockerfile predates the
  newly integrated main. This task does not change that test or Dockerfile.
  `python3 /tmp/aq-checkpoint-current-main.py` passed all 28 tests, 0 failed,
  0 skipped. This temporary helper loads the unchanged test module and remaps
  only its `Path('/aq/main')` comparison directory to `/tmp/aq-current-main`,
  populated with `git show main:Dockerfile.worker` from `/aq/git-source`.
