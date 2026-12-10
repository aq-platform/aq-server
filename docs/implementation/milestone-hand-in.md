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

## Successor integration (2026-12-10)

Recovered the complete retained patch through `result.review.patch` for report
`fd518ab2-703a-4fdc-8fac-d2f62d2fe701`. Its head is the requested
`ce0fffc9b9a4e825ec01b76d1677901ba0b2e8d7`; its raw SHA-256 was verified as
`e67a208644aeb96e506a1e410f7dae25f6647fb487e57423b754f8252816f10b`.
Applied the milestone changes while preserving the current checkout's already
integrated Settings, observation and terminal changes. Kept main's
`0259_delivery_reporting_settings_digest.sql` and
`0260_release_unlinked_verified_source_exports.sql`. The new migration is
`0261_milestone_presentations.sql`; its format stamp, media guard boundaries
and upgrade regression now use 261.

This sandbox has no Git metadata or `/aq/main`, so this is source integration,
not a Git rebase. No commit, push or PR/merge-queue operation was performed.
PostgreSQL integration still needs the merge-group database shards. The
installation delivery-document rule above still needs applying outside this
repository. Current-attempt checks are reported in the final result; historical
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
