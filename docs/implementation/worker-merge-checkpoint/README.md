# Workspace merge checkpoint: upstream technical handoff

Task: `1f008bb0-c09e-4ad1-b7b4-5f0a4734b063` (aq-server).
Upstream implementation owner: aq-worker task
`66f5e13b-e7f0-4bc5-a2ea-ef91a115068f`.

The supervisor instructed this attempt to diagnose in `/tmp`, supply a tested
unified diff, and leave aq-server runtime code and its immutable worker pin
unchanged. This directory is a technical handoff, not an applied runtime fix.
The proposed patch applies to aq-worker revision
`54aa2f7a0177022cefc1e148b818ae77cd5afbae`, the source selected by
`vendor/worker-candidate.json`. No worker revision or protected-check evidence
was invented. Upstream must integrate and publish the fix before aq-server
refreshes its worker pin with the repository tools.

## Reproduced root cause

Seeded node Git repositories use partial clones (`blob:none`). Checking out
the task tip and current main hydrates their blobs, but can leave an ancestor
blob absent. Even a conflict-free merge needs that ancestor when both branches
edit different portions of the same file.

At the pinned worker revision:

- `crates/aq-node-git/src/record_merge.rs:15`,
  `NodeGit::merged_snapshot`, invokes `merge-tree` at line 36 with `via: None`
  at line 47. Unlike checkout, this supplies no attempt-scoped promisor
  connection for fetching the missing historical blob. The command fails;
  line 50 then reports `missing merge tree`, hiding the Git failure.
- `crates/aq-node-git/src/lib.rs:864`, `Node::checkpoint`, already holds the
  trusted remote, but its call at line 880 does not pass a connection into
  `record_snapshot` (line 1683) or `merged_snapshot` (line 1701).
- `crates/aq-worker/src/native/launch/claude_docker.rs:300`,
  `try_checkpoint`, collapses the error through `failed` (line 350) and
  `None => failed(error)` (line 391) to `CheckpointError::PushFailed`.
- `crates/aq-agent-channel/src/channel.rs:601`, `failure_response`, turns
  that into `commit_failed` / `effect: unknown` at line 668. Only unapplied
  refusals receive a `request_id`, and even that value is null (line 693).
  The request timeout at line 153's `Credentials::checkpoint` implementation
  also becomes the same undifferentiated error.

The new clean-merge test fails against the unmodified pinned source:
`0 passed; 1 failed`, HTTP 502, `missing merge tree`, and the reported
`commit_failed` / `effect: unknown` response. It passes with the patch.
This establishes a concrete matching failure mode; production node logs for
the four historical requests were not available to independently confirm their
individual causes. Their exact original task tree was not replayed.

## Proposed change

[proposed.patch](proposed.patch) is a unified diff against the pinned worker.
It uses zero context (`--unidiff-zero` when applying) so blank patch context
lines do not trigger the containing repository's trailing-whitespace checks.
It passes the trusted `Via` from `Node::checkpoint` through snapshot recording
into merge planning and diff checks. It checks the merge command's exit status
before parsing its output, retaining a redacted Git diagnostic in node errors.

Commit failure responses gain a non-null UUID `request_id` (also in the channel
request log) and a `cause_code`, distinguishing node stage failures, timeout,
busy, merge refusal, framing refusal, and invalid commit IDs. Raw Git output
and credentials do not enter the response. Existing `code`, `effect`, HTTP
status, and non-commit refusal shapes are preserved.

The effect-unknown test injects a lost confirmation after the real node records
the merge. It waits for publication, then re-reads `aq/merge-clean` via the
channel's existing `/v1/agent/workspace/fetch` endpoint. The returned task ref
proves the merge landed despite the failure. Retrying the identical snapshot
returns that same commit; counting task-side commits excluding main gives one.
No new reconciliation endpoint is needed. If a fetch still shows the old task
head while a background push is pending, it does not prove permanent failure;
retry the same snapshot and re-read the ref.

## Reproduction and checks

All Rust build outputs and downloaded dependencies were outside `/aq/work`:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo
mkdir -p /tmp/aq-worker-investigation
tar -xzf vendor/aq-worker-source.tar.gz -C /tmp/aq-worker-investigation
```

Apply the unified diff with `git apply --unidiff-zero proposed.patch` in that
extracted workspace, then run the commands
below from `/aq/work`. To reproduce the red test, apply only the test-file
hunk adding `clean_merge_checkpoint_includes_migrations_and_both_parents` and
its helper, replacing any new error variants with `PushFailed` on the baseline.
The initial test used `PushFailed` and failed before production changes; the
final patch's lost-confirmation case also tests the new diagnostic variants.

New tests (both in `aq-agent-channel`, `tests::checkpoint`):

- `clean_merge_checkpoint_includes_migrations_and_both_parents`: seeded
  blobless cache, a task behind main, independent content edits with a clean
  merge, a new `migrations/0001_new.sql`, and task-ref publication with parents
  exactly `(task head, main head)`.
- `effect_unknown_merge_rereads_task_ref_and_retries_without_duplicate_commit`:
  the real merge lands before a simulated failure; fetch confirms its task
  ref; identical snapshot retries create no duplicate commit.

Extended existing test:
`a_commit_request_is_refused_without_a_node_or_with_a_bad_message` covers
non-null request IDs and cause codes for malformed/refused input, content
refusal, busy, timeout, node failure, and invalid commit IDs.

Verification results are recorded in the final task handoff. Runtime patch
publication, upstream checks, aq-server pin refresh and hosted checks on the
refreshed product revision remain outstanding. No real migration was added;
the migration path above is an isolated test fixture.

Commands run (all exit 0 unless explicitly marked red; Rust commands use the
exports above):

| Command | Outcome |
| --- | --- |
| `cargo test --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-agent-channel --features environment-try clean_merge_checkpoint -- --nocapture` | Before fix: exit 101, 0 passed / 1 failed, `missing merge tree`, HTTP 502. After fix: exit 0, 1 passed. |
| `cargo test --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-agent-channel --features environment-try --lib` | 36 passed, 0 failed; repeated after the final signature refactor. Includes both new tests and the extended error matrix. |
| `cargo test --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-node-git --features environment-try --lib` | 128 passed, 0 failed. |
| `cargo test --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-node-git --features environment-try recorded_merge` | 2 passed, 0 failed after the final signature refactor: `tests::recorded_merge_is_pinned_and_preserves_both_parents` and `tests::recorded_merge_requires_resolution_and_keeps_ancestry_for_an_unchanged_tree`. |
| `cargo test --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-agent-channel --lib` | Default features: 23 passed, 0 failed. |
| `cargo clippy --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-node-git -p aq-agent-channel --all-targets --features environment-try -- -D warnings` | Passed. |
| `cargo clippy --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-agent-channel -p aq-node-git --all-targets -- -D warnings` | Default features: passed. |
| `cargo clippy --manifest-path /tmp/aq-worker-investigation/Cargo.toml -p aq-worker --lib --features project_environments -- -D warnings` | Passed; compiles the changed real worker callback. Worker library tests and the full upstream feature matrix were not run. |
| `cargo fmt --manifest-path /tmp/aq-worker-investigation/Cargo.toml --all --check` | Passed. |
| `python3 /tmp/aq-worker-investigation/scripts/build-budget.py --base-dir /tmp/aq-worker-upstream` | Passed: 105 integration test binaries, limit/ceiling 105. The comparison checkout is pinned `54aa2f7a` with the proposed source patch; no Cargo manifests or test targets differ. This is not a comparison to live upstream main. |
| `cargo fmt --all --check` | aq-server checkout: passed. |
| `python3 scripts/check-test-targets.py` | aq-server checkout: passed, all integration entry points have targets. |
| `python3 scripts/worker_session_vendor.py` | Passed: shared sources still match the immutable worker pin. |
| `git -C /tmp/aq-worker-upstream diff --check` | Passed. |
| `git -C /tmp/aq-worker-upstream apply --reverse --check --unidiff-zero /aq/work/docs/implementation/worker-merge-checkpoint/proposed.patch` | Passed; retained unified diff matches the tested seven source files. |

Intermediate local checks found a refusal-shape regression, a missed private
call-site argument and a Clippy argument-count warning. These were corrected;
the final affected checks above pass. No test failure was hidden or skipped.

## Delivery limits

Acceptance criteria 1–3 have executable regression evidence in the proposal,
but the aq-server product still has the unfixed immutable worker candidate.
Its runtime acceptance criteria are therefore not yet met. Upstream must
apply/review this proposal, integrate current aq-worker main, run its affected
checks and merge it. This task can then refresh the worker archive and derived
sources from that protected revision and run aq-server-side checks. The patch
has not been merged into live upstream main and was not published upstream by
this attempt. Original production node logs and exact historical trees were
not available here.
