# Done results held unpublished (11ea08ad)

## Delivery and retention are separate

For an attempt without a Git grant, D3 accepts a successful retained result and
waits for the automatic publisher. Previously that publisher started from the latest
`profiled_delivery_evidence` source head AQ published, or the lineage base if
there is no recorded head. This is not necessarily the attempt's admitted base
or the current remote head. Even an attempt admitted on current main can hit
`target_moved` when AQ's last published head is older, or candidate creation can
conflict before there is any publication dispatch to reconcile.

Previously that definitive refusal became `unpublished` evidence, followed by
`rework_required/delivery_unpublished`. Replacement then refused to reuse the
same source with `replacement_after_unpublished_delivery_needs_new_source`.
The retained checkpoint was not deleted by that sequence. The publisher now
starts from the retained lineage's own base, keeping AQ's recorded head separately
for compare-and-swap advancement. Both values are saved in the publication fence;
existing fences that used a single head remain readable. After a definitive
`target_moved` refusal it re-applies the same retained checkpoint on the observed target, with distinct,
replayable candidate and publication operations. It permits three such
re-applications. A real conflict still produces unpublished rework and preserves
the original checkpoint; ambiguous publication stays held for reconciliation.

`result.publication.show` and `result.publication.redispatch` use
`aq_delivery::retained_publication::identity`, whose lookup requires a
`delivery_git_grants` row and a `delivery_pushed_results` task ref. They do not
cover this automatic publisher. Their `exact retained result not found` error
does not prove that an imported checkpoint is absent. No new recovery route or
authorization is introduced by this fix.

The current-base regression seeds an older recorded AQ head, then has the Git
peer publish directly on the admitted base as the actual target. It verifies
publication without a re-application, source-head advancement and idempotent replay.
It failed against the inherited publisher before the base-selection fix.
The conflict regression verifies
that the original source-owner confirmation is still readable after rework.
Its conflict reply must include a hex-encoded path for its declared count of
one: an empty list with `conflict_paths_truncated=false` is a protocol error,
not evidence of a conflicting candidate.
The companion malformed-reply regression exercises that invalid reply explicitly:
the publication fence is released, delivery stays held, and the same source-owner
confirmation remains readable. The valid-conflict case also checks the recorded
conflict reason, rebased candidate identity and base, and replay without Git I/O.

## Recovery of the reported results

This sandbox has no access to review-marketplace's live database or central Git
store. The following is a recovery classification of the reported evidence,
not a claim that the objects were inspected or any result was recovered here.

| Result | Reported state | Recovery |
| --- | --- | --- |
| `11160b05` (CI-LOCAL), `a38f1d00` (CI receipt), `69726056` (CP2), `1ddbc654` (HANDOFF-FIX) | Unpublished delivery rework | Recover the original imported checkpoint if its central retention is still active. The new publisher does not reopen final rework rows. |
| CP2's other held result (task `4d15effb`; result ID not supplied) | A second unpublished hold was reported | Obtain its exact report ID and digest first, then use the same retention checks and recovery procedure. |
| `e17e573f-e661-49f0-b89d-1da22b64f3ba` (HANDOFF-FIX, current admitted base) | Same hold; publication lookup cannot find it | Inspect the automatic publisher's evidence and original source confirmation; a current admitted base alone does not establish which target was used for publication. |
| `beccceed` (HANDOFF-FIX) | Already on main via publication `5ddf84ad`, according to the task report | Verify that exact publication and settle the outstanding task/attempt ownership. It does not need another source publication. |

An owner with access to the server's retained report and central Git can recover
the first two rows without another agent run:

1. Read the exact report by its full report ID and digest revision. For a
   bundle-import attempt, follow its `source_receipt_ids` to
   `source_transfers.import_operation_id`. The validated confirmation binds the
   report, admitted repository/generation, `manifest.source.base`,
   `manifest.checkpoint` and the central retention receipt. Do not rely on
   `delivery_result_facts` for these attempts: those facts are recorded only for
   Git-grant attempts.
2. Inspect `profiled_delivery_evidence` for that attempt and source operation.
   Read `source_retention_releases` and inspect the central retention handle to
   establish current object availability. Held claims protect checkpoints from
   the settled-task retention sweep. An old report whose task was subsequently
   settled and released needs an availability check before promising recovery.
3. Export the exact base-to-checkpoint patch using the read-only
   [retained-result recovery procedure](../operations/retained-result-recovery.md).
   Apply it through the owner's normal reviewed publication process on current
   main. Conflicts require resolution; do not overwrite main or infer that an
   ambiguous earlier push failed.
4. Reconcile outstanding attempt ownership before using `task.complete` with
   the owner's reason. Its rejections now identify `task_held_by_attempt`,
   `task_not_active`, `task_managed_by_playbook` or `graph_rejected`. A new attempt
   granted immediately after abandonment explains the reported completion
   rejections independently of retention.

If the central checkpoint is no longer available, recovery requires an
independently preserved exact patch or a fresh attempt. An owner-authorized
fresh retry is also available when source recovery is not chosen. Neither
inspection nor this document grants authority to publish or complete a task.

## Sandbox verification (2026-12-05)

The supplied tree already included the publisher/base-selection changes and the
valid conflict-path fixture. This follow-up adds the malformed-reply regression,
final conflict-evidence assertions and replay coverage. The production publisher
code remains as supplied.

Cargo checks use `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo`. Database tests use a disposable PostgreSQL 15 instance
under `/tmp`, with `DATABASE_URL=postgresql://postgres@127.0.0.1:55432/postgres`.
They use synthetic Git/Graph peers and do not inspect the live held results.

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked profiled_results::auto_settlement56::publication:: -- --test-threads=1` | Passed: 12 tests, including the previously failing conflict regression and the malformed-reply regression. |
| `cargo test -p aq-server --features project_environments --test it_profiled --locked profiled_results::auto_settlement56:: -- --test-threads=2` | Passed: 65 tests on the final Rust source, including publication, playbook recovery, redispatch and replacement cases. |
| `cargo test -p aq-server --test it_dashboard --locked dashboard_task_knowledge::lifecycle::owner_completes_a_task_by_hand_only_when_nothing_else_owns_its_outcome -- --exact` | Passed: 1 test, covering all four completion rejection codes. |
| `cargo test -p aq-delivery --lib --locked` | Passed: 159 tests. |
| `cargo fmt --all --check` | Passed. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |
| `python3 scripts/migration_catalog.py` | Passed: 216 contiguous migrations. |
| `python3 scripts/build-budget.py` | Passed against ceilings: 74 test binaries; aq-server 116531 library lines. Main-relative comparison unavailable. |
| `python3 scripts/renumber-migrations.py --check` | Unavailable: exit 2 because the snapshot has no Git metadata or `origin/main`. No migration was changed. |

The supplied `/aq/main` comparison copy is absent. The temporary database was
stopped after testing. No commit, push or live publication/recovery was performed.
