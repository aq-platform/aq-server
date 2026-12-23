# Managed checkpoint custody

When a running managed attempt records a Git checkpoint, its worker uploads
the exact commit to the server's existing source-transfer API. AQ Git retains
the commit under `refs/aq-git/transfers/<artifact_id>`. The server confirms
the active ref, commit ancestry, and required source custody before storing
the Git acknowledgement and returning a `CentralRetentionReceipt`.

If AQ releases the attempt after a proven loss or node revocation, the
successor gets a fresh export of the highest sequenced confirmed checkpoint.
An attempt with no such receipt keeps the existing launch-export recovery
path. If the confirmed checkpoint cannot be exported, AQ waits for that
source. The task ref and the lost-attempt stop and effects requirements retain
their existing semantics.

## Coordinated aq-worker change

Start from `aq-platform/aq-worker@a14e90613a43fd0da76ed7a18aea721ff64c935c`
(0.5.1), the exact source revision in `vendor/worker-candidate.json`. The
managed implementation of `POST /v1/agent/workspace/commits` is
`ManagedRecording::record` in
`crates/aq-worker/src/native/launch/claude_docker/managed.rs`. The existing
managed source upload in `crates/aq-worker/src/native/result/source.rs` runs
after a verified stop. Reuse its bounded artifact transport for the live path
without taking a stopped proof or changing the terminal result journal.

1. After the existing local snapshot validation and retention, durably
   journal the immutable checkpoint commit, transfer and operation identities,
   and its positive integer `checkpoint_sequence` (at most `i64::MAX`).
   Allocate strictly increasing sequences in checkpoint creation order within
   one attempt. Export the checkpoint with the frozen launch base, repository
   identity and binding generation. Keep the snapshot and same identities
   through retries. Run this while the attempt is active, outside the worker's
   physical launch lock.
2. Use the worker's authenticated source-transfer client. Send
   `POST /v1/execution/sources/begin` with the usual `identity`,
   `operation_id` and checkpoint `manifest`, plus `checkpoint_sequence` as
   a top-level JSON integer. The existing chunk, status and finalize request
   schemas are unchanged. Upload `manifest` and `bundle` via
   `PUT /v1/execution/sources/{transfer_id}/{file}`, then call
   `POST /v1/execution/sources/finalize`. A sequence is reserved for one
   transfer even when the upload is interrupted. Resume the original transfer
   and chunk identities and offsets after retryable errors, reading them back
   via `POST /v1/execution/sources/status` if needed.
3. Return a successful workspace checkpoint response only after verifying
   the receipt against the frozen transport and persisting it locally.
   Finalize replays return the stored receipt. Preserve local work and the
   pending upload on a retryable error. Treat loss of execution authority as
   the end of live upload eligibility. The existing stopped result path
   continues to omit `checkpoint_sequence` and Git-grant checkouts continue
   to use their task-ref push and LFS exchange.

Deploy the server migration and endpoint before enabling this worker path. A
successful receipt commits with AQ's running-attempt authority check. If loss
wins that check, a partially uploaded or unacknowledged checkpoint cannot
become the successor's base. Git LFS enabled repositories need the
checkpoint's tracked LFS bytes in central custody before acknowledgement.
