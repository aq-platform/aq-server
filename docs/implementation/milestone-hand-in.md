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
