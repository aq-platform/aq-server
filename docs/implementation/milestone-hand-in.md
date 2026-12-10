# Milestone hand-in and delivery policy

`task.milestone.set` stores revisioned capture requirements on the existing
result policy model; a clear stores an inactive revision. `task.work` reports
the current milestone flag and policy. No historical results are backfilled.

`result.present` accepts agent-channel JSON with headline, summary, optional
HTTPS demo_url and files `{requirement_id, filename, data_base64}`. The server
resolves the attempt from its credential; a different attempt_id is forbidden.
Validated input bytes are staged by attempt until report recording transfers
them into the existing result media generation, receipt and retention model.
PNG/MP4 storage codec ceilings still apply. `global.results.presentation`
Settings lower admission sizes/count and control text lengths. A video-only
hand-in gets a neutral PNG poster through that same pipeline.

The Results detail exposes `presentation` and its existing media assessment.
Delivery `work.read` exposes `facts.milestone_handin_complete`: true for an
ordinary recorded result, or when a milestone has a nonblank headline and
summary plus all required retained, available captures. This is a fact only;
no server settlement operation holds delivery on it.

There is no default delivery document in this repository:
`aq-role-settings::store::delivery_document` returns an empty document at
revision zero until the installation saves one. Update the installation's
Settings delivery document (`global.documents.delivery`) before authoring its
next delivery playbook with this rule:

> On the successful-result path, before publication or completion, if
> `facts.milestone_handin_complete` is
> false, hold delivery with reason `milestone_handin_incomplete`. Do not publish
> or complete that result until a subsequent read says it is true. Treat
> ordinary tasks as complete for this hand-in check. Keep all existing review,
> CI and merge decisions in the playbook.

This installation Settings edit is outside this source assignment. Existing
activated playbooks need reauthoring to consume the added fact.

## Main integration and migration collision retry (2026-12-10)

Continued the retained implementation without reimplementing it. This sandbox
has no `.git` and the promised `/aq/main` copy is absent. GitHub's public compare
API identified common ancestor `881f537d6a984c512377a0d2eff79f91edc6b14e` and 66
files changed on supplied main `38038b79e713de721553b7dba46535d50358ca18`.
Their blobs were downloaded under `/tmp`, checked against Git blob hashes, and
integrated with three-way file merges; there were no conflicts. The four
overlapping files retain the milestone dependency, module, Settings backend,
and command additions alongside main's changes. This integrates source only;
no Git rebase, commit, push or PR/queue mutation was performed.

Used `scripts/renumber-migrations.py`'s `rewriter` and `apply_changes` helpers
to rename the milestone migration to `0260_milestone_presentations.sql`.
Its SQL differs only in the state-format stamp (259 to 260). Updated the
`media36` include, function-body boundary and both SQL foreign-key boundaries
to 260. Updated the existing `it_schema` regression to upgrade from main's
259 to 260 and restart/refuse drift at 260. Git blob hashes confirm that all
259 historical migrations match supplied main byte for byte.

The initial Rust build exposed main's new `Backend::list` project-scope
parameter and revised `Unit`/`Read` types, which the retained milestone backend
lacked. Updated that global backend to accept and ignore `Option<Uuid>`, return
`Unit::new` with the pattern key and revision, and fill optional read metadata
with `Read::default()`, matching the other global Settings backends. No limits
changed.

Checks in this retry use `CARGO_TARGET_DIR=/tmp/aq-target`,
`CARGO_HOME=/tmp/aq-cargo`, and `CARGO_INCREMENTAL=1`:

- `python3 /tmp/aq-verify-source.py`: passed; source scope, main migration blob hashes,
  unchanged milestone SQL apart from its format stamp, unchanged build budget.
- `python3 scripts/migration_catalog.py`: passed, 260 contiguous migrations.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py`: 2 passed.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`: 7 passed.
- `cargo fmt --all --check`: passed.
- `python3 scripts/build-budget.py`: ceilings passed (74 integration binaries,
  aq-server 139664 lib lines); origin/main comparison unavailable.
- `python3 scripts/renumber-migrations.py --check`: exit 2, no Git history.
- `node /tmp/aq-pg/check-media-upgrade.mjs`: passed using disposable
  `@electric-sql/pglite`. Applied all 260 migrations; schema, accounting and
  exact installed guard bodies validate at 259 and 260; restored human-only
  uploader FK and former guard body are refused at 260. This supplements,
  and does not replace, native PostgreSQL integration and Docker smoke checks.

Rust checks on the final source:

- `cargo test -p aq-server --lib --locked store::media36::tests::function_bodies_follow_frozen_migration_boundaries -- --exact`: passed, 1 test across every frozen migration boundary, including 260. The initial run failed compilation on the old Settings API; the rerun passed after the compatibility fix.
- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones:: -- --skip milestone_stages_png_mp4_attaches_and_satisfies_evidence`: passed, 3 tests.
- `cargo test -p aq-server --test it_server --locked commands:: -- --skip settings_commands::`: passed, 10 tests.
- `cargo test -p aq-server --test it_schema --locked migration_catalog:: -- --skip node_slots_135_preserves_existing_counts_at_one_and_defaults_new_nodes_to_two --skip latest_observation_event_has_an_unfiltered_ordered_index`: passed, 5 tests.
- `cargo test -p aq-server --test it_schema --locked schema36_media::milestone_upgrade_attests_attempt_uploaders_and_refuses_media_guard_drift -- --exact`: exit 101 at fixture setup (`DATABASE_URL` unset); compiled, native upgrade/restart remains unverified.
- `cargo test -p aq-playbook-authoring --lib --locked builtin::`: passed, 7 tests.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed with `-D warnings`.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`: passed with `-D warnings`.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`: passed with `-D warnings`.

Native database-backed PNG/MP4 staging, report attachment/evidence and HTTP
attempt-authorization tests were not rerun. Database-dependent recovery feature
integration suites, Docker smoke jobs and CodeScene were unavailable and not run.
CI status and PR #656 requeue are unverified; the scoped sandbox provides no
publication/queue operation. The external installation delivery-document rule
described above still needs applying and activated playbooks need reauthoring.
No commit, push, AQ result-client submission or external Settings edit was made.
Build output, downloads, disposable checks and caches stayed under `/tmp`.

The source diff was reviewed against the initial checkout and supplied main.
Only main integration, migration renumbering, startup/upgrade boundaries, the
milestone Settings compatibility fix and this evidence update changed.

## Startup attestation retry (2026-12-10)

The retained migration was already numbered 0259 in this checkout. Its media
guard replacement and removal of the human-only uploader foreign key were not
reflected in `store/media36.rs`. As a result, startup rejected the migrated
database as guard-body drift; correcting only that comparison would still
leave the schema validator requiring the removed foreign key. Both checks now
follow the 0259 boundary. Older prefixes still require their original guard
and foreign key; current schemas reject a restored uploader foreign key.

The existing `it_schema` binary now covers upgrade from 258, restart at 259,
and refusal of the former guard or human-only foreign key. The existing unit
test checks the expected function bodies across every migration boundary.
No migration SQL, build budget, command contract or historical result changed
in this retry.

Disposable SQL verification used PostgreSQL in WebAssembly (`@electric-sql/pglite`,
installed under `/tmp/aq-pg`, with npm cache under `/tmp/aq-npm-cache`):
`node /tmp/aq-pg/check-media-upgrade.mjs` passed. It applied all 259 migrations,
confirmed both validators accept schema 258, reproduced the old validator's
refusal at 259, verified the new schema/accounting queries and exact installed
guard body, and checked refusal of a restored uploader FK or former guard.
This exercises the SQL but does not replace native PostgreSQL integration or
the Docker smoke jobs.

This checkout has no `.git` or `/aq/main`. The public Git tree API for the
supplied main commit `881f537d6a984c512377a0d2eff79f91edc6b14e` returned a complete
inventory ending at 0258. Git blob SHA-1 checks confirmed that all 258 historical
migration files match that commit exactly; 0259 is the only added migration.
GitHub's public job metadata confirms
the reported failures occurred in `scripts/smoke` and `scripts/execution-smoke`;
the job-log download API returned HTTP 403 (repository admin rights required).
The startup mismatch above was reproduced locally; the full CI logs and green
smoke runs remain unverified. No commit, push or PR mutation was performed.

Checks in this retry use `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo`:

- `cargo build -p aq-server --bin aq-server --locked`: passed (standalone
  production-feature build, without the test-support feature).
- `cargo test -p aq-server --lib --locked store::media36::tests::function_bodies_follow_frozen_migration_boundaries -- --exact`:
  passed, 1 test across every migration boundary, including 259.
- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones:: -- --skip milestone_stages_png_mp4_attaches_and_satisfies_evidence`:
  passed, 3 tests (attempt ownership/text, media validation/Settings, conditional
  executive startup instructions).
- `cargo test -p aq-server --test it_server --locked commands:: -- --skip settings_commands::`:
  passed, 10 tests, including publication and scoped routes for both commands.
- `cargo test -p aq-server --test it_schema --locked schema36_media::milestone_upgrade_attests_attempt_uploaders_and_refuses_media_guard_drift -- --exact`:
  compiled, then exit 101 at fixture setup: `DATABASE_URL` is unset. Native
  upgrade/restart behavior is not claimed as verified by this test.
- `cargo test -p aq-playbook-authoring --lib --locked builtin::`: passed, 7
  tests, including the milestone completeness fact contract.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`:
  passed.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`:
  passed.
- `cargo fmt --all --check`: passed after formatting the new test.
- `python3 scripts/migration_catalog.py`: passed, 259 contiguous migrations.
- `python3 scripts/test-migration-catalog.py`: passed, 2 tests.
- `python3 scripts/test-renumber-migrations.py`: passed, 7 tests.
- `python3 scripts/build-budget.py`: ceilings passed (74 integration binaries;
  aq-server 138815 lib lines); main ratchet comparison unavailable.
- `python3 scripts/renumber-migrations.py --check`: exit 2 because the checkout
  has no Git history; the supplied `/aq/main` copy is also absent.

The database-backed PNG/MP4 attachment/evidence and HTTP attempt-authorization
tests were not rerun in this retry. Both Docker smoke jobs and CodeScene were
not run. The external installation delivery-document edit described above
remains outside this source assignment.

## Earlier retained-work retry (2026-12-10)

The supplied tree retained the implementation below but still named its
migration `0255_milestone_presentations.sql`, duplicating the established
`0255_escalation_recommended_choice.sql`. The tree also includes migrations
0256 through 0258. The repository's renumbering helpers moved only the milestone
migration to `0259_milestone_presentations.sql` and changed its state-format
stamp from 255 to 259. Its SQL is otherwise unchanged.

The catalog check initially failed on the duplicate. After renumbering,
`python3 scripts/migration_catalog.py` reports 259 contiguous migrations.
`PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py` passes
2 tests and `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`
passes 7 tests. `cargo fmt --all --check` passes, and
`python3 scripts/build-budget.py` passes the ceilings (main comparison unavailable).

The checkout has no Git history and `/aq/main` is absent, so the normal
`python3 scripts/renumber-migrations.py --check` cannot compare against
`origin/main`. The explicit rename used that script's `rewriter` and
`apply_changes` helpers with the supplied catalog as the numbering evidence.
No commit, push, PR or installation Settings mutation was performed.
PostgreSQL and Docker are unavailable. The reported image/synthetic-worker
CI failures contained only exit-code tails; those jobs must rerun in CI.

Additional checks run in this retry, with `CARGO_TARGET_DIR=/tmp/aq-target`
and `CARGO_HOME=/tmp/aq-cargo`:

- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones:: -- --skip milestone_stages_png_mp4_attaches_and_satisfies_evidence`: 3 passed (ownership/text, file validation/Settings and conditional startup).
- `cargo test -p aq-server --test it_server --locked commands:: -- --skip settings_commands::`: 10 passed, including both published commands and scoped routes.
- `cargo test -p aq-server --test it_schema --locked migration_catalog:: -- --skip node_slots_135_preserves_existing_counts_at_one_and_defaults_new_nodes_to_two --skip latest_observation_event_has_an_unfiltered_ordered_index`: 5 passed, including all migration state-format stamps.
- `cargo test -p aq-playbook-domain --lib --locked host10::`: 14 passed.
- `cargo test -p aq-playbook-authoring --lib --locked builtin::`: 7 passed, including the milestone fact/no-server-gate contract.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`: passed.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`: passed.

Database-backed milestone staging/attachment/evidence and HTTP authorization
tests were not rerun because `DATABASE_URL` is unset. Database-backed recovery
feature integration tests, both Docker smoke jobs and CodeScene were also not
run in this retry. The preceding attempts' results are not evidence of a green
CI run for this tree.

The verification below belongs to the previous attempt, before this retry.

## Sandbox verification

All Cargo commands used `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo`; no build artifacts are part of the source change.

Passed:

- `cargo check -p aq-server --tests --locked`.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- `cargo fmt --all --check`.
- `cargo test -p aq-server --test it_server --locked commands:: -- --skip settings_commands::`: 10 passed.
- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones:: -- --skip milestone_stages_png_mp4_attaches_and_satisfies_evidence`: 3 passed (attempt ownership/text, conditional startup, PNG/MP4 and Settings admission).
- `cargo test -p aq-playbook-authoring --lib --locked builtin::`: 7 passed.
- `cargo test -p aq-playbook-domain --lib --locked host10::`: 14 passed.
- `cargo test -p aq-agent-grants --lib --locked`: 14 passed.
- `python3 scripts/migration_catalog.py`: 255 contiguous migrations.
- `python3 scripts/build-budget.py`: ceilings passed; comparison against main unavailable.

Unavailable or failed checks:

- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones::`: 3 passed, 1 failed at fixture setup because `DATABASE_URL` is unset. The PNG + MP4 staging, result attachment, detail/evidence and policy-clear database flow is therefore unverified here.
- `cargo test -p aq-server --test it_access --locked agent_route_grants::milestone_present_refuses_another_attempt_through_both_channels -- --exact`: failed at fixture setup because `DATABASE_URL` is unset. Both channel authorization paths compile; runtime coverage requires PostgreSQL.
- An initial `cargo test -p aq-server --test it_server --locked commands::` also selected 16 database-backed `settings_commands::` tests; those failed for the same missing database. The corrected command above excludes those tests.
- `python3 scripts/renumber-migrations.py --check`: cannot compare migrations without Git/main history. `/aq/main` is absent. No fetch, merge, commit or push was performed.
- `PYTHONPATH=/tmp/aq-python PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 protocol/commands/v1/check.py`: fails on the pre-existing command ordering (`worker.slot.release` precedes `worker.enroll` in the original snapshot). A sorted intermediate snapshot also exposed the unchanged `question.ask` params digest mismatch. Existing command entries and their order are preserved; only the two assigned commands are added.
- Database-backed feature-on integration suites and CodeScene were not run in this sandbox. The required CI checks must execute them.
- `PYTHONPATH=/tmp/aq-python PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 protocol/results-feedback/v1/check.py`: reaches the compatibility digest assertion and fails on the unchanged dashboard-read schema's stale fixture digest. The fixture expects `acd558...`; the unchanged schema hashes to `6a0e0b...`. The pre-change actions schema also differed from that fixture's actions digest. Those pre-existing fixture updates are outside this task.
- `PYTHONPATH=/tmp/aq-python PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 protocol/dashboard-actions/v1/check.py`: existing request/disposition validation reaches the compatibility digest assertion and fails there as well; retained compatibility digests are stale. Generated action schema diff was reviewed: only the milestone action and its uniquely named input definition are added; the existing `Requirement` union is unchanged.

The dashboard-actions compatibility fixture's own actions digest was updated
for this change; its unrelated dashboard-read digest remains untouched.
`PYTHONPATH=/tmp/aq-python PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 /tmp/aq-milestone-schema-check.py`
passed: image/video requirements, summary-only and clear payloads validate,
unknown input fields fail, the prior requirement union is preserved and the
updated actions fixture digest matches. This was a disposable sandbox check;
the retained regression assertions live in the existing `it_server` binary.

Final checks also passed:

- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`. An initial dependency download failed DNS resolution; the retry completed successfully.
- `AQ_REGENERATE_COMMANDS=1 cargo test -p aq-server --test it_server --locked commands::milestone_commands_are_published_with_their_scoped_routes -- --exact`: 1 passed. After regeneration, only the two assigned command additions were retained, preserving every original entry and its order. The normal 10-test command suite then passed again against the final document.
- `cargo test -p aq-playbook-authoring --lib --locked --features project_environments builtin::`: 12 passed. The first run exposed an old expectation of the vendor-only `work.read` contract; that test now compares against the extended catalog, and the rerun passed.
- `cargo run -p aq-server --locked --example dashboard_actions_contract -- --check`: no schema drift.
- `PYTHONPATH=/tmp/aq-python PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 /tmp/aq-new-command-check.py`: both new command schemas/digests validate; all pre-existing command entries remain unchanged. The disposable check compared the original snapshot retained under `/tmp` with the final document.

- `cargo run -p aq-server --locked --example results_feedback_contract -- --check`: no schema drift.
- `cargo clippy -p aq-playbook-authoring --all-targets --locked --features project_environments -- -D warnings`: passed after the feature-test expectation correction.

The final protocol diffs were reviewed. No unrelated command reordering or
schema-definition replacement is retained.
