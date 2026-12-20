---
name: aq-tasks
description: Inspect AQ Platform v2 work, diagnose routing and dependencies, and create, revise, or hand off tasks using the v2 CLI.
---

# AQ v2 tasks

Use the connection mode in `aq-cli`. Host examples omit the connection flags.
Discover the caller's grants with `aq commands --all`.

## Inspect work

- In a task sandbox, use `aq whoami` and `aq task show self` to identify the
  assignment. Use `aq task children` and `aq task history` when granted.
- As owner, use `aq projects list`, `aq tasks list --project "$project_id"`,
  and `aq tasks show "$task_id" --project "$project_id"`. Follow returned cursors.
- For a task that is waiting, check its state and dependency graph, then inspect
  its routing and attempts as owner. A route, offer, or held slot does not prove
  an agent started. Use session detail for the observed execution state.

```sh
aq task graph show --project-id "$project_id" --task-id "$task_id"
aq task route history --task-id "$task_id"
aq task work --project-id "$project_id" --task-id "$task_id"
aq session show --session-id "$session_id"
```

## File or revise work

Use the project's observed revision when creating work as owner. Set an
explicit schedulable state only when the user wants the work started.

```sh
aq projects show "$project_id"
aq tasks create --project "$project_id" --expected-project-revision "$revision" \
  --title "$title" --body "$body" --acceptance-criteria "$criteria" --task-state draft
```

A granted agent can inspect `aq task create --help` and use `--parent self`
for an authorized subtask. Use `aq run task.graph.create --describe` for a
related set that should be filed together. For edits, activation, dependencies,
or owner retries, check the corresponding command's help and read the current
target revision before submitting. Reconcile revision conflicts by rereading
and reviewing the requested change. Use `aq operation show` in the sandbox or
the owner operation lookup for uncertain mutations before resubmitting.

### Acceptance criteria an agent can meet

1. Every acceptance criterion is something the agent can show inside its
   sandbox: a test, a command and its output, a file.
2. Each criterion names the interface that delivers it (the command, route,
   Setting, file or function).
3. "CI passes on the exact revision", "merged", "deployed" and "verified live"
   are never agent criteria. Delivery, the owner or an operator checks those
   after the result.
4. Work in another project is filed in that project, and the task that needs
   it gets a dependency edge (`task.dependency.cross_project.add`), not a
   criterion that reaches into the other repository.

## Estimate story points

When estimating work, save the estimate in the task’s numeric `story_points`
field so lists and rollups can read it. Use the project’s sizing scale within
AQ’s range of 1–1000. Leave unknown estimates unset. A size label or an
estimate written in the description alone leaves the numeric field unset.

On versions that accept estimates at creation, include `"story_points": 5`
in the create payload, or on each estimated task in `task.graph.create`.
For the owner CLI example above, if `aq tasks create --help` has no story
points flag, create the draft, read its task `version`, and set the estimate
with `task edit`. Use the same edit to revise an existing estimate.

```sh
aq tasks show "$task_id" --project "$project_id"
aq task edit --project-id "$project_id" --task-id "$task_id" \
  --expected-version "$task_version" --story-points 5
aq tasks show "$task_id" --project "$project_id" --json
```

Verify that the returned task has `"story_points": 5` before reporting it
as estimated. Omitting the field on an edit preserves the current estimate.
To clear it deliberately, pass JSON null with `--param 'story_points:=null'`.

## Handoff

Use the worker result claim for assigned execution work as described in
`aq-workspaces-and-git`. For an owner closing an active task by hand,
`aq task complete` applies only when no attempt holds the task. Task completion,
retry after a settled attempt, and reopening a task that never had an attempt
have different preconditions. Inspect each command's live help before use.

## Holds and pauses

Every task hold names what ends it; `task.work` shows it in words. A limit hold
ends when its Setting changes, a quarantine or the never-granted hold when the
task gets new input (an edit, a comment by a person or supervisor, an answer) or
a node's build changes. An owner retry with a reason still ends any of them.
`task.pause` (with a reason and the task version) holds a task until
`task.resume`; a running attempt continues, but nothing new starts.

## Recover an oversized retained retry patch

For a ready task that is routed but receives no attempt, read `task.work` and
its digest finding. `retry_patch_exceeds_budget` means retained retry input
exceeds the configured startup budget. A supervisor can use `task.retry` with
`fresh=true`, the current expected task version, and a reason to discard that
input. The next attempt checks out the published task branch head (merging the
current source as required), without applying the retained patch. Earlier
results and retained evidence remain on record. Verify a new Started receipt.
Alternatively, raise the startup budget in Settings and let admission try again.

## Milestones and capture requirements

Mark a task as a milestone when it delivers a user-visible step forward worth
showing in the Results feed. Routine fixes, refactors and maintenance normally
do not need one. Owners and supervisors use `task.milestone.set` after reading
the task's current version:

```sh
aq task milestone set --project-id "$project_id" --task-id "$task_id" \
  --expected-version "$task_version" \
  --param 'requirements:=[{"kind":"image","description":"Show the completed checkout","count":1},{"kind":"video","description":"Demonstrate placing an order","count":1}]'
aq task work --project-id "$project_id" --task-id "$task_id"
```

Each requirement has kind `image` or `video`, a one-line description within
the configured limit (128 bytes by default), and a positive count. AQ assigns IDs (`capture-1`, `capture-2`, …)
and fills the capture metadata defaults. The work read reports `milestone`
and `capture_policy`, including these IDs. Set `requirements` to `[]` for a
summary-only milestone, or JSON `null` to clear it. Configure admission limits
under the Settings key `global.results.presentation`. A video-only milestone
also reserves one media slot for its automatically generated PNG poster.
