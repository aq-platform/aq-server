# PR description: version-free harness catalog and node model capabilities

Consume aq-worker catalog 0.1.1 and admission 0.3.5 from
`3f06b424743bb89838a676092e48511c69634862` (worker PR #249).
The catalog vendor directory is the unmodified output of the worker's
`scripts/vendor-harness-catalog.py`. Generated admission profiles, recipe pins,
selection constants and provider-record Definitions use that same catalog.
Provider-record Definitions pin its installed-bundle recipe version 2; image
recipe version 1 remains separately checked against its own exact digest.
New launches use version-free profile and recipe IDs without aliases; old
stored definitions and attempts remain history.

Authenticated schema-3 control reports now supply bundle installation, digest,
exhaustive runnable models and known model denials to selection. Reports are
shared only by enrolled slots of the same machine, must be fresh and newer than
the runtime registration, and are rechecked at the admission fence. Missing
model fields do not establish support for models with catalog CLI floors.
Codex gpt-6.3-astra's floor comes from the catalog.

## Rollout order, maintenance window and rollback

Do not deploy this server alone to running legacy workers. There was **no worker
image published for 3f06b424** as of the owner's gate release; worker image repair
b7d9f1a3 is a deployment prerequisite, not work performed by this PR. Verify a
published worker image includes that revision's catalog, Definitions and model
capability reports before scheduling the maintenance window.

1. Pause automatic dispatch and manual launches fleet-wide. Keep the old server
   and old workers together while every legacy attempt drains and publishes its
   final result. Do not restart or upgrade a worker holding a legacy attempt.
   Take a verified restorable PostgreSQL snapshot and matching configuration/
   Definitions backup, plus each drained node’s state/journal backup, before
   applying migration 0275.
2. During the same paused maintenance window, stop the drained node workers,
   deploy this server and regenerate/install server Definitions and admission
   configuration from the pinned worker revision, then upgrade the stopped node
   workers to the verified matching image and restart them. Thus the server
   switches first, **with all node workers stopped and launches paused**.
3. Keep launches paused until every enabled slot registers the new runtime and
   publishes a fresh inventory, and its machine reports installed catalog-digest
   bundles and model capabilities. Rebuild adapter Definitions with the new
   profiles/recipes; do not relabel old retained bodies. Check one new launch per
   enabled harness before reopening dispatch. Hold or explicitly remove any
   offline legacy node from launch eligibility until it is upgraded; it must not
   rejoin automatically with old IDs.
4. If validation fails, leave dispatch paused and stop the new workers. Before
   reverting binaries, drain any new canary attempts with the matching new pair.
   Retain a post-canary database snapshot, node journals and result evidence
   before any restore.
   The old binary cannot read state format 275: restore the pre-window database
   snapshot together with the previous server **and** its matching Definitions/
   configuration, then restore the previous worker images, node state and
   registrations.
   Keep records created during the window in the retained post-canary snapshot
   for audit/reconciliation; never translate their IDs into legacy aliases.
   Resume only after the old pair and restored historical records are verified.
   If a safe database restore is unavailable, keep launches paused on the new
   pair until repaired. Do not roll back one side with launches enabled.

The window ends only after those checks, not after a fixed elapsed time. No live
rollout, image publication, commit or push is performed by this workspace change.
