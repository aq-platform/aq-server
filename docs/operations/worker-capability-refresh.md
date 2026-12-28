# Worker capability refresh

`worker.capabilities.refresh` gets a fresh capability inventory from one live
worker node on its current boot. It does not stop, drain or hand off the
attempts running there. Use it when a node with free slots stays at a poll
decision such as `hosted_workspace_environment_not_listed` after an environment
was admitted. `worker.stop` would hand off its running attempts.

Only the owner and the global supervisor can run it. The supervisor reaches
it through the owner bridge. A project supervisor is refused with "Only the
owner or the global supervisor can refresh a worker node's capabilities".
Task agents do not see it.

```sh
aq worker capabilities refresh --param operation_id=$(uuidgen) \
  --param node_id=<node> --param boot_id=<boot> --param reason='PG17 not listed'
```

Parameters: `operation_id`, `node_id` and `reason` (1-2048 characters) are
required. `boot_id` is the boot you expect, as `worker.list` shows it; leave it
out to mean the current boot. `wait_ms` (0-35000, default 35000) bounds the
wait.

## What it does

1. It checks the node. Each refusal is recorded and answered with HTTP 409
   (404 for an unknown node) and a `reason_code`:
   - `node_not_found`: no node has this ID.
   - `node_offline`: the node is revoked, or has not sent a heartbeat within
     `workers.offline_after_secs`.
   - `node_not_registered`: the node has registered no boot.
   - `boot_mismatch`: the node is on another boot (`current_boot_id`), or it
     restarted while the command waited.
   - `observation_quota_full`: the node's observation quota is exhausted
     (`observation_quota` names the resource, its use and its limit). Free the
     quota first, as in [observation transport recovery](observation-transport-recovery.md).
2. It asks the node to report now. When one of the node's receivers lists
   `capabilities_refresh_v1` in `X-AQ-Receiver-Features`, the server queues a
   `capabilities_refresh_v1` receiver job, `{kind, operation_id}` with the
   refresh's operation ID. The receiver leaves that ID in each polling slot.
   The slot's next idle poll checks the environment requirements again (see
   aq-worker's `docs/operations/environment-requirements.md`) and sends a
   fresh inventory. A receiver that does not list the feature gets no new job
   or field, and the worker reports on its own schedule as before.
3. It waits for the node's next inventory commit on that boot and answers
   `outcome: refreshed` with `previous_inventory_revision` and the newer
   `inventory_revision`. If nothing is committed in time, it answers
   `no_new_inventory`. In that case read the node's inventory diagnostics in
   `worker.list`, because the worker is not getting its reports accepted.

`receiver_job` in the answer and the receipt says whether the job was queued:
`{"kind": "capabilities_refresh_v1", "queued": true, "reason_code": null}`, or
`queued: false` with one of these reason codes:

- `receiver_unsupported`: no receiver of the node advertises the feature.
- `worker_check_active`: another worker check is queued or running on the node.
  A node runs one check at a time (`worker.check.list`).
- `node_not_enrolled`: the node is not an enrolled worker.
- `operation_in_use`: another worker request already uses this operation ID.
- `not_queued`: the job could not be stored.
- `not_attempted`: the refresh was refused before it reached the node.

A queued job is an ordinary worker check. It shows in `worker.check.list` and
completes with the receiver's report. The report's `details.admission_deferral`
is the node's admission deferral code after the reprobe, or `null` when the
node admits. While the job is open it blocks the node's other worker checks.
A job that no slot acts on expires like any other check.

Without the job, the worker sends its inventory on its own schedule: about
every half of its TTL (at most 30 s) while it is idle, and close to expiry
while its slots are busy. On every commit the server derives again what the
node lists, including admitted environments, from current state. The server
never writes a node's inventory itself, because running attempts'
material-presence reports are bound to the worker's own report.

If the fresh revision still leaves an environment out, a refresh is not the
fix. Look at the node's environment readiness (`environment_ready`), the
harness bound (`admitted environments not listed on node` in the server log),
and the poll decision.

## Receipt

Every outcome after validation is kept in `worker_capability_refreshes`. The
record holds who asked (`caller_kind`, actor), the node, the boot, the reason,
the outcome, the revisions, `requested_at_ms` and `completed_at_ms`. Read it
with `worker.capabilities.refresh.show --param operation_id=<id>`. Repeating
the same `operation_id` with the same content (`wait_ms` aside) answers the
recorded receipt again. Other content under that ID is a 409.
