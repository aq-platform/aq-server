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

The default delivery text
(`crates/aq-playbook-authoring/defaults/delivery/source.md`) does not contain
this rule. An installation that wants it adds the rule to its library playbook
`delivery` with `playbook.library.edit` and then runs
`playbook.library.compile`. The rule is in force only when the active run
contains it:

> On the successful-result path, before publication or completion, if
> `facts.milestone_handin_complete` is
> false, hold delivery with reason `milestone_handin_incomplete`. Do not publish
> or complete that result until a subsequent read says it is true. Treat
> ordinary tasks as complete for this hand-in check. Keep all existing review,
> CI and merge decisions in the playbook.

This installation Settings edit is outside this source assignment. Existing
activated playbooks need reauthoring to consume the added fact.

A store held at an earlier migration has no milestones: the startup policy
read and result recording (`lock_budgets`, `attach`) return early when
`current_capture_policy` or `result_presentation_files` is absent, as
`aq-role-settings` does for its own table. Without this, schema-33 attempt
tests failed with 500 `unavailable` at startup composition.

The result revision's `artifacts` stays empty as on main, so the revision is
immutable while media arrive. Presented media appear in `presentation.media`
and `assessment.artifacts`.

## Successor integration (2026-12-10)

Recovered the complete retained patch through `result.review.patch` for report
`fd518ab2-703a-4fdc-8fac-d2f62d2fe701`. Its head is the requested
`ce0fffc9b9a4e825ec01b76d1677901ba0b2e8d7`; its raw SHA-256 was verified as
`e67a208644aeb96e506a1e410f7dae25f6647fb487e57423b754f8252816f10b`.
Applied the milestone changes while preserving the current checkout's already
integrated Settings, observation and terminal changes. Kept main's
`0259_delivery_reporting_settings_digest.sql` and
`0260_release_unlinked_verified_source_exports.sql`. The new migration was
renumbered as main moved; after main gained `0266_playbook_source_children.sql`
it is `0267_milestone_presentations.sql`, and its format stamp, media guard
boundaries and upgrade regression use 267. The check records below name the
numbers current when each ran.

This sandbox has no Git metadata or `/aq/main`, so this is source integration,
not a Git rebase. No commit, push or PR/merge-queue operation was performed.
PostgreSQL integration still needs the merge-group database shards. The
installation delivery rule above still needs a library edit and compile
outside this repository. Current-attempt checks are reported in the final result; historical
attempts' test results are not evidence for this checkout.

## Checks in this successor

All Rust commands below use `CARGO_TARGET_DIR=/tmp/aq-target` with incremental
builds. New tests remain in the existing library/domain test binaries.

- `python3 scripts/migration_catalog.py`: passed, 261 contiguous migrations.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py`: 2 passed.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`: 7 passed.
- `cargo fmt --all --check`: passed.
- `python3 scripts/build-budget.py`: passed ceilings (74 integration binaries,
  139764 aq-server library lines); main comparison unavailable.
- `python3 scripts/renumber-migrations.py --check`: exit 2, no Git metadata.
- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones:: -- --skip milestone_stages_png_mp4_attaches_and_satisfies_evidence`: 3 passed.
- `cargo test -p aq-playbook-domain --lib --locked host10::`: 14 passed.
- `cargo test -p aq-server --test it_profiled --locked profiled_results::results_feedback::milestones::`: exit 101 at fixture setup (`DATABASE_URL` unset); 3 non-database tests passed.
- `cargo test -p aq-server --test it_server --locked commands:: -- --skip settings_commands::`: 10 passed.
- `cargo test -p aq-server --lib --locked store::media36::tests::function_bodies_follow_frozen_migration_boundaries -- --exact`: 1 passed.
- `cargo test -p aq-server --test it_schema --locked schema36_media::milestone_upgrade_attests_attempt_uploaders_and_refuses_media_guard_drift -- --exact`: exit 101 at fixture setup (`DATABASE_URL` unset).
- `cargo test -p aq-server --test it_access --locked agent_route_grants::milestone_present_refuses_another_attempt_through_both_channels -- --exact`: exit 101 at fixture setup (`DATABASE_URL` unset).
- `cargo test -p aq-playbook-authoring --lib --locked builtin::`: 7 passed.

Protocol checks:

- `PYTHONDONTWRITEBYTECODE=1 python3 protocol/results-feedback/v1/check.py`
  and `PYTHONDONTWRITEBYTECODE=1 python3 protocol/dashboard-actions/v1/check.py`
  initially could not import `jsonschema`.
- Installed Python wheels under `/tmp/aq-python` (verified against PyPI SHA-256),
  then ran `PYTHONPATH=/tmp/aq-python PYTHONDONTWRITEBYTECODE=1 python3 protocol/results-feedback/v1/check.py`
  and `PYTHONPATH=/tmp/aq-python PYTHONDONTWRITEBYTECODE=1 python3 protocol/dashboard-actions/v1/check.py`.
  Both validate their fixtures up to stale compatibility-digest assertions,
  then exit 1. The dashboard-read schema was not changed by this task; its
  fixture digests are stale. The results-feedback compatibility fixture also
  references a stale dashboard-actions digest. These unrelated fixtures were
  left unchanged.

A disposable PostgreSQL package was extracted under `/tmp`, but it could not
be initialized: this sandbox maps only UID 0, and switching to a non-root
PostgreSQL user fails with `Invalid argument`. No native database tests passed.
Docker smoke, database feature suites, CodeScene and PR/merge-group checks
were not run. No external delivery Settings were changed.

Clippy on the final source:

- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed, exit 0.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`: passed, exit 0.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`: passed, exit 0.

Reviewed the retained patch and integrated source, including migration boundaries,
command/schema additions, media attachment, Settings and both skill changes.
No Cargo target directory or generated Python caches remain in the worktree.

## Required-check repair (2026-12-10)

The retained implementation authored delivery `work.read` as version 2.12.0,
adding `milestone_handin_complete`, but the host's exact-contract admission
only accepted delivery reads through 2.9.0. Delivery artifacts therefore failed
admission, including fixtures used by environment and result-fact tests.
The repair admits the exact milestone contract on delivery namespaces while
preserving historical catalog fingerprints and rejection of other contracts.
The delivery integration assertions now expect the milestone contract, and
check that all other commands and events remain unchanged.

This checkout has neither Git metadata nor `/aq/main`. PostgreSQL executables,
`DATABASE_URL`, Cargo nextest and Python `jsonschema` are unavailable. No Git
publication, queue operation or installation Settings edit was attempted.
The delivery rule above remains an installation action (library edit and compile).

Checks run for this repair (all Rust commands export
`CARGO_TARGET_DIR=/tmp/aq-target`):

- `python3 scripts/migration_catalog.py`: exit 0, format 261.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py`: exit 0,
  2 tests passed.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`:
  exit 0, 7 tests passed.
- `python3 scripts/renumber-migrations.py --check`: exit 2; no Git repository
  or `origin/main` is present.
- `python3 scripts/build-budget.py`: exit 0; 74 integration binaries,
  139803 aq-server library lines; ceilings only, no main comparison.
- `python3 protocol/commands/v1/check.py`: exit 1, missing `jsonschema`.
- `cargo nextest --version`: unavailable, nextest is not installed; focused
  Rust tests use libtest instead.
- Baseline `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_environments::host12_is_catalog_2_5_0_and_serves_the_delivery_record -- --exact`:
  exit 101, 1 failed; stale assertion expected 2.9.0 but authored read is 2.12.0.
- `cargo fmt --all --check`: exit 0.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook host10_accepts_the_delivery_records_catalogs_2_6_0_to_2_10_0 -- --exact`:
  exit 0 but selected zero tests; this invocation is not validation evidence.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::host10_accepts_the_delivery_records_catalogs_2_6_0_to_2_10_0 -- --exact`:
  exit 0, 1 passed; includes milestone-contract admission, historical contracts,
  Host9 rejection and altered-contract rejection.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_environments::host12_is_catalog_2_5_0_and_serves_the_delivery_record -- --exact`:
  exit 0, 1 passed; Host12 admits the milestone delivery record while retaining
  its pinned catalog fingerprint.
- `cargo test -p aq-server --locked --features project_environments --test it_profiled profiled_results::results_feedback::milestones::`:
  exit 101; 3 passed (attempt/text scoping, file validation, conditional
  executive startup); the PNG/MP4 hand-in test failed at fixture setup because
  `DATABASE_URL` is unset. This does not verify criteria 1–2 against PostgreSQL.
- `cargo test -p aq-server --locked --features project_environments --test it_server commands:: -- --skip settings_commands::`:
  exit 0, 11 passed, including both milestone commands' scoped routes.
- `cargo test -p aq-playbook-domain --lib --locked --features project_environments host10::`:
  exit 0, 14 passed.
- `cargo test -p aq-playbook-authoring --lib --locked --features project_environments builtin::`:
  exit 0, 12 passed, including the milestone hand-in fact and environment
  delivery authoring.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`:
  exit 0, no warnings.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`:
  exit 0, no warnings.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`:
  exit 0, no warnings.

Final review: the repair changes host contract admission, three existing
integration-test files and this evidence note. No migration, budget, command
surface, skill or installation Settings file was changed by this repair;
the retained implementation already contains those task additions. All 42
focused Rust cases that do not need a database passed. The PostgreSQL hand-in
case failed at fixture setup; database feature suites, HTTP authorization,
Docker/Graph integration, CodeScene and merge-group CI were not verified here.
The installation still has to add the delivery rule (library edit and compile).

## Work response contract repair (2026-12-10)

The retained tree already contains the exact milestone `work.read` admission
repair above. A second defect remained: the human Work endpoint always emits
`milestone` and `capture_policy`, but `HumanWork` in `human-graph-1` declares
neither and disallows additional properties. Ordinary tasks therefore also
produce invalid Work responses. The environment and result-fact tests named
in the failed feature-on run validate these responses in shared helpers
(`native_offers::holds::work` and
`auto_settlement56::playbook::result_facts::work_reasons`).

The repair publishes both optional Work fields, preserving older response
examples, and reuses the existing results-feedback capture policy definitions
verbatim. A deterministic regression in the existing `it_dashboard` binary
covers ordinary tasks, summary-only milestones, image/video requirements,
and rejection of malformed nested policies. It also checks equality with
the results-feedback policy definitions to prevent the two contracts drifting.

The linked GitHub job page requires sign-in to view logs; the AQ task comment
provides failing test names but no assertion traces. This diagnosis is based
on the retained source and local regression, not a claim to have read those
traces. The sandbox has no PostgreSQL executables or `DATABASE_URL`, only
UID 0 mapped, no Git metadata, and no `/aq/main`. Database feature suites and
comparison/rebase against current main remain unavailable. Publication and
requeueing PR #666 belong to the runner; no commit or push was attempted.

Checks for this repair (Rust builds use
`export CARGO_TARGET_DIR=/tmp/aq-target`):

- `cargo test -p aq-server --locked --features project_environments --test it_dashboard human_work::work_schema_accepts_milestone_capture_policy -- --exact`:
  before the schema fix, exit 101, one failure on the ordinary task response;
  after the fix, exit 0, one passed. The latter also checks summary-only,
  image/video and malformed-policy cases, and shared definition equality.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_environments::host12_is_catalog_2_5_0_and_serves_the_delivery_record -- --exact`:
  exit 0, one passed on the retained admission repair.
- `cargo test -p aq-server --locked --features project_environments --test it_playbook playbook_host9::delivery::host10_accepts_the_delivery_records_catalogs_2_6_0_to_2_10_0 -- --exact`:
  exit 0, one passed.
- `cargo test -p aq-playbook-authoring --lib --locked --features project_environments builtin::`:
  exit 0, 12 passed, including the milestone fact contract.
- `cargo test -p aq-server --locked --features project_environments --test it_profiled profiled_results::results_feedback::milestones::`:
  exit 101, three passed (scoping, codecs/Settings, startup); one failed at
  fixture setup (`DATABASE_URL` unset), so PostgreSQL attachment and evidence
  behavior remain unverified. Policy set/clear and HTTP authorization also
  remain unverified against PostgreSQL.
- `cargo fmt --all --check`: exit 0.
- `python3 scripts/migration_catalog.py`: exit 0, 261 contiguous migrations.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-migration-catalog.py`:
  exit 0, two passed.
- `PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-renumber-migrations.py`:
  exit 0, seven passed.
- `python3 scripts/build-budget.py`: exit 0, ceilings pass (74 integration
  binaries, 139803 aq-server library lines); main comparison unavailable.
- `python3 scripts/renumber-migrations.py --check`: exit 2, no Git repository.
- `cargo nextest --version`: exit 101, nextest unavailable. The full matching
  feature-on CI command could not run here; its database-dependent failures
  have not been classified as flaky or claimed resolved by a full rerun.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`:
  exit 0, no warnings.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`:
  exit 0, no warnings.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`:
  exit 0, no warnings.
- `cargo test -p aq-server --locked --features project_environments --test it_dashboard human_work::work_and_history_examples_match_the_schema -- --exact`:
  exit 0, one passed; older Work and history responses remain valid.

Reviewed the final diff: only the human Work schema, its README, one regression
in the existing dashboard test binary and this evidence note changed in this
repair. The retained Settings and both skill updates remain in place. No
timing-sensitive test or integration binary was added. No generated Python
cache or Cargo output remains in the worktree. The installation's external
delivery rule described above is still pending.
