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

Validation used PostgreSQL 17.12 with `CARGO_HOME=/tmp/aq-cargo`,
`CARGO_TARGET_DIR=/tmp/aq-target` and `CARGO_INCREMENTAL=1`:

- `cargo test -p aq-server --test it_dashboard -- human_work::worker_build::project_supervisor_reads_immutable_attempt_build_and_foreign_project_is_refused --exact --nocapture`:
  1 passed, 0 failed, 0 ignored.
- `cargo test -p aq-server --test it_dashboard -- human_work:: supervisor_turns::owner:: dashboard_swarm::`:
  137 passed, 0 failed, 0 ignored. Includes all three new tests above, the
  updated refusal test and the owner/global inventory and swarm regressions.
- `cargo test -p aq-human-work -p aq-command-registry`:
  aq-human-work 94 passed, aq-command-registry 58 passed; both 0 failed,
  0 ignored. Both doctest suites contain 0 tests and pass.
- `cargo clippy -p aq-server -p aq-human-work -p aq-command-registry --lib --test it_dashboard -- -D warnings`:
  passed with no warnings, including the final test fixture.
- `cargo fmt --all --check`: passed.
- `python3 scripts/check-test-targets.py`: passed.
- `python3 scripts/migration_catalog.py`: passed (342).
- `python3 scripts/renumber-migrations.py --root /tmp/aq-integration --check`:
  passed; the new migration follows main's 0341 with no renumbering needed.

Latest fetched main is b7965ede197299b979181189cba5431397bd5cd0, already an
ancestor of the supplied task base. The integration checkout reports already
up to date; no conflicts or unresolved paths. Migration 0342 is provisional
until AQ delivery. Publication and hosted checks remain with AQ; the sandbox
has no `aq` CLI to start the hosted checks playbook.
