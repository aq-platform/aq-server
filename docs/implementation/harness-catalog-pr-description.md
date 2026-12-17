# PR description: version-free harness catalog and node model capabilities

Consume aq-worker catalog 0.1.1 and admission 0.3.5 from
`3f06b424743bb89838a676092e48511c69634862` (worker PR #249).
The catalog vendor directory is the unmodified output of the worker's
`scripts/vendor-harness-catalog.py`. Generated admission profiles, recipe pins,
selection constants and provider-record Definitions use that same catalog.
Provider-record Definitions pin its installed-bundle recipe version 2. Image
recipe version 1 has its own exact digest check. New launches use version-free
profile and recipe IDs without aliases. Stored Definitions and attempts remain
available as history.

Authenticated schema-3 control reports now supply bundle installation, digest,
exhaustive runnable models and known model denials to selection. Reports are
shared only by enrolled slots of the same machine, must be fresh and recorded at
or after the runtime registration, and are rechecked at the admission fence. Missing
model fields do not establish support for models with catalog CLI floors.
Codex gpt-6.3-astra's floor comes from the catalog.

The server's official worker source candidate now pins merged worker revision
`21109e21f176d9572238534a095aedee7a842375` (PR #251). Its public
`aq-protocol` source and machine-v1 fixture match the vendored bytes.

## Rollout order, maintenance window and rollback

The repaired aq-worker PR #251 image establishes the version-free ID baseline.
`ghcr.io/aq-platform/aq-worker:sha-21109e21f176d9572238534a095aedee7a842375@sha256:237fd54804846c06863ae63175746359a15a6ede1dbebd78adddf5666e3e9f6d`
supersedes the earlier candidate. Its publish workflow enables
`project_environments` only. Bundle routing needs `provider_records` on the
server and on the worker so the worker sends schema-3 bundle reports. Before
scheduling the cutover, verify a feature-enabled image from the repaired worker
source and the matching server build. The rollout owner confirmed the order.
Deploy the server Definitions before the verified worker image reaches nodes,
within the same paused window.

1. Pause automatic dispatch and manual launches fleet-wide. Keep the old server
   and old workers together while every legacy attempt drains and publishes its
   final result. Do not restart or upgrade a worker holding a legacy attempt.
   Take a verified restorable PostgreSQL snapshot and matching configuration/
   Definitions backup, plus each drained node’s state/journal backup, before
   applying migration 0279.
2. During the same paused maintenance window, stop the drained node workers,
   deploy this server, and install freshly generated Definitions and admission
   configuration from the pinned worker revision. Then upgrade the node workers
   to the verified matching image and restart them.
3. Keep launches paused until every enabled slot registers the new runtime and
   publishes a fresh inventory, and its machine reports installed catalog-digest
   bundles and model capabilities. Run one controlled canary launch per enabled
   harness before reopening dispatch. Keep offline legacy nodes out of launch
   eligibility until they are upgraded.
4. If validation fails, leave dispatch paused. Drain any new canary attempts
   with the matching new pair, then stop the new workers.
   Retain a post-canary database snapshot, node journals and result evidence
   before any restore.
   Restore the pre-window database to return to the previous state format,
   together with the previous server **and** its matching Definitions/
   configuration, then restore the previous worker images, node state and
   registrations.
   Use the retained post-canary snapshot to audit and reconcile records created
   during the window with their original IDs.
   Resume only after the old pair and restored historical records are verified.
   If a safe database restore is unavailable, keep launches paused on the new
   pair until repaired. Do not roll back one side with launches enabled.

The window ends only after those checks, not after a fixed elapsed time. No live
rollout, image publication, commit or push is performed by this workspace change.
