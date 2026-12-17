# Retry a task to diagnose it without publishing the result

Use this when a task must run again only to diagnose a problem and its result
must not be published or put into the merge queue until someone decides to
deliver it. On 2026-12-10, task e259 was dequeued after merge-queue timeouts
and retried to diagnose only. Its successful result was delivered
automatically and re-entered the merge queue ahead of an owner-released pull
request. A comment on the task does not stop delivery. A delivery hold does.

There is no separate retry mode. Combine `task.retry` with a delivery hold in
`publish` mode. Both are owner write commands in the server command catalog
(`crates/aq-command-registry/src/catalog/operations.rs`). Run `aq commands` to
see the ones you may call. An owner calls them directly. A global supervisor or
the task's project supervisor calls them through the supervisor command
channel. A project supervisor cannot hold or release a task in another
project.

## Choose the mode

- `publish` keeps the result unpublished. AQ pushes no branch, opens no pull
  request and creates no merge operation for the held task until the result is
  released. Use it for a diagnosis-only retry.
- `queue` lets AQ publish a pull request for review but stops it before the
  merge queue. Its release must name the exact pull request and published head.
  Use it when the result should be reviewable on the forge but not merged.

## Command sequence

1. Retry the task as usual (`task.retry`). The retry releases the
   predecessor attempt.
2. Before the retry's attempt reports a result, record the hold with a fresh
   operation UUID:

   ```sh
   aq run task.delivery.hold \
     --param project_id="$project" --param task_id="$task" \
     --param operation_id="$hold" --param mode=publish \
     --param reason="Retry to diagnose only; do not publish or queue" \
     --param release_condition="Owner reviewed the diagnosis and asked to deliver it" \
     --json
   ```

   The response is the saved hold. `owner` records who recorded it
   (`{"kind":"owner","id":…}`, or `{"kind":"supervisor","id":…,"owner_id":…}`).
   Repeating the same request returns the same hold. Reusing the operation ID
   with changed fields is refused.

   AQ refuses the hold (`delivery dispatch already started for this result`)
   if the task's current result already started publishing, as a result
   delivered before the retry has. A hold cannot stop a dispatch that has
   already started. Record it after the retry releases that result's attempt
   and before the new attempt reports. A pull request that is already queued
   needs `pull_request.dequeue`, not a hold.
3. When the retry reports, check the hold with `task.delivery.show`, or
   `task.work` for the task:

   ```sh
   aq run task.delivery.show --param project_id="$project" --param task_id="$task" --json
   ```

   Each hold shows its `mode`, `reason`, `release_condition`, `owner`,
   `active` state and `current_revision.result_id`: the result being retained.
   While the hold is active, `task.work` lists a `delivery_admission_held`
   readiness reason with the same `hold_id`, `mode` and `result_id`, and the
   release condition as its `wake_condition`. The result, its claim on the
   task and its delivery run wait in place. Nothing is published.
4. To deliver the result, release it with a fresh operation UUID, the
   `hold_id` and the exact `result_id` from `current_revision`:

   ```sh
   aq run task.delivery.release \
     --param project_id="$project" --param task_id="$task" \
     --param operation_id="$release" --param hold_id="$hold" \
     --param result_id="$result" \
     --param evidence="Diagnosis reviewed; deliver this result" --json
   ```

   For a `queue` hold, also pass `pull_request` and `published_head` from
   `current_revision`.

   The release record names the actor who released the hold, using the same
   form as the hold's `owner`. It is immutable. Repeating the same request
   returns the saved record. Reusing the operation ID with changed fields is
   refused. A release that names a result other than the current one is
   refused with a conflict. This happens, for example, when another retry
   replaced the result after you inspected it. A hold that does not belong to
   the task is not found. Delivery then continues on its next pass and
   publishes the released result once. Repeating the release or its publish
   step does not push again. Other delivery gates, such as required checks and
   other holds, still apply.

To keep the result unpublished for good, do not release the hold. A later
result, such as another retry or a correction, needs its own release because a
release applies only to the result it names.

Use the delivery hold rather than a task dependency (`task.dependency.add` with
`resume_held`) to stop delivery of a retry. In the incident above, the
dependency was refused twice with `replacement_effects_unreconciled` while the
retry was in progress.

## Tests

`it_profiled` test
`profiled_results::auto_settlement56::playbook::publication_recovery::admission_holds::diagnosis_retry`
covers this sequence: a retry whose successful result arrives after a
`publish` hold, the operator notice, refused stale and foreign releases, replay
of the hold and the release, and one publication after release.
