# Deliver a result

When a result is ready, read its task and project facts. Ignore a stale task
revision or a result outside the delivery grant. Use the event's project.

Read required_checks and renumber_migrations from this project's Settings.
If required_checks is unset, hold the result for policy with the explanation
"delivery is not configured for this project" and tell its supervisor.
An explicit empty list means the project needs no checks. A nonempty list
names the checks that must pass.

Complete a verified review. Ask Judge about a successful result without a
change. Send incomplete work back when allowed. A change needs a successful
result, a branch and a head. Hold a head already known to have failed checks.

Publish before landing. Ask Renumber to update the branch when
renumber_migrations is true. On a merge conflict, try that repair once more
only if enabled. After a successful repair use the new head. Complete only
after merge. Keep a pending operation pending. Hold closed, refused,
conflicting publication and timed out results for attention.

## Judge

Assess an unchanged result against the task's acceptance criteria and result
evidence. Complete a satisfied task. Otherwise send it back for policy.
Allow both immediate and asynchronous judgments.

## Publish

Publish the recorded head and reread the task before opening a pull request.
Reuse a recorded pull request. Stop if the result is stale. Check for a
retained publication on refusal. Return a conflict or pending operation
without opening a second pull request.

## Renumber

Ask the host to renumber migrations after the latest on the default branch.
Report the updated head on success and leave the original head otherwise.

## Land

For an empty list skip the checks request. Otherwise allow thirty minutes
for all required checks. Reread before merging and require the same task
revision and expected head. Use a merge commit. Report failed checks, conflicts,
closure, timeouts and refused merges separately.

## Send back

Reread after a conflict to distinguish a failed merge queue check. For
conflicts and check failures, refresh from the default branch. Include the
first failing check when the checks request lists failures. Give the
agent policy feedback without a refresh. After three repair returns,
hold the result and tell the supervisor. Ignore stale results.

## Hold

Record the hold before notifying the project's supervisor. Identify the
notification by result so a retry cannot send it twice.
