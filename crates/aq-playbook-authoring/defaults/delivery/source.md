# Deliver a result

When a result is ready, read its task and project facts. Ignore a stale task
revision or a result outside the delivery grant. Use the event's project.

Read required_checks and renumber_migrations from this project's Settings.
If required_checks is unset, hold the result for policy with the explanation
"delivery is not configured for this project" and tell its supervisor.
An explicit empty list means the project needs no checks. A nonempty list
names the checks that must pass.

Complete a verified review. A result whose agent said it is blocked needs
input. Ask Judge about a successful result without a change, with or without
a head; one not judged met needs input. Resume a failed result once, whether
or not its agent took turns; after that it needs input. A change needs a
successful result, a branch and a head. Hold anything else for policy: it has
no task branch head to deliver.

A result needs input. When the task changed since its attempt started (its
text, dependencies, grants, an owner or supervisor comment or an answered
question), send it back with that new input. Otherwise hold it as needs_input
and tell the supervisor the task needs an answer. Delivery decides again by
itself when the task's facts change; nothing is retried on a timer.

Publish before landing. Ask Renumber to update the branch when
renumber_migrations is true. When landing reports failed checks or a conflict
(a merge queue removal included), first refresh from the default branch: ask
Renumber again when renumber_migrations is true and land a new head. With the
head unchanged, rerun the failed checks once and land again; both answers go
on. Send it back only when that landing fails too. Complete only after merge.
Keep a pending operation pending. Hold closed, refused and conflicting
publication results for attention. A check timeout ends the run without a
hold or a return: the next announcement checks the same work again.

## Judge

Assess an unchanged result against the task's acceptance criteria and result
evidence. Criterion lines read met, not met or pending. A pending line that
names only what delivery itself does (hosted CI, merge, deploy) counts as
met: delivery does it. Complete a satisfied task. Otherwise it needs input.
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

For an empty list skip the checks request. Otherwise wait
longest_check_wait_ms (the project's facts, handed in by the parent) for all
required checks. The host ends that wait itself: allow six hours for its
answer. Reread before merging and require the same task revision and
expected head. Use a merge commit. Report failed checks, conflicts, closure,
timeouts and refused merges separately.

## Send back

Reread after a conflict to distinguish a failed merge queue check. Every
return refreshes from the default branch. Include the first failing check
when the checks request lists failures. Give the agent policy feedback or new
input. Except for new input, return only when max_returns == 0 or returns <
max_returns (the project's delivery.max_returns; 0 is no limit). Otherwise
hold the result and tell the supervisor. Ignore stale results.

## Hold

Record the hold before notifying the project's supervisor. Identify the
notification by result so a retry cannot send it twice.
