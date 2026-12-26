# Task-scoped workspace binding reapproval

When a target binding changes and keeps its repository, AQ reevaluates read
sources under the current sharing policy. Revision-only edits keep the commit.
Generation changes move eligible read pins to the current configured head
automatically, including during startup and periodic rechecks. A replacement
repository or a write source pinned to an earlier generation requires a new
`task.workspace.request`. A read pin whose sharing policy no longer allows
access stays held until sharing is restored and AQ can recheck it or the task
can make a new request. See [Target project policy](task-workspaces.md#target-project-policy).

An owner reapproval can approve a pending read request, refresh an approved
read share to the current head, or restore a stale read pin at the same
repository and generation when the policy still lets the home project ask.

A supervisor uses `question.ask` with its usual `project_id`, `task_id`,
`operation_id`, `question`, `choices` and `recommended_choice`. Add
`workspace_approval` to bind one choice before AQ presents it:

```json
{
  "option_id": "c1",
  "scope": {
    "home_project_id": "<home project UUID>",
    "task_id": "<task UUID>",
    "workspace_id": "<home workspace UUID>",
    "target_project_id": "<target project UUID>",
    "target_project_revision": 2,
    "access": "read"
  }
}
```

`c1` means the first displayed choice (`c2` the second, through `c10`). AQ
validates the task, workspace, sharing policy, current target revision and
read access, then stores the scope in that option. The exact scope is also
included in the question text shown to the owner, including Discord. An
escalation of an existing scoped question also renders its stored scope when
the caller supplies other display text. Changing or removing scope under the
same operation ID is refused. Use a new operation ID for a new scope. The scope is visible in `question.show`/`question.list`
options; an offered scope alone is never evidence of approval.

The real owner answers the normal pending decision with `question.answer`
using `option_id: "c1"` and its expected revision (normally `"1"`), or the
corresponding AQ/Discord button. AQ retains the display label, selected option,
answering owner and answered decision revision (normally `2`). A global
supervisor or owner calls `workspace.binding.reapprove` naming that decision,
its **answered** revision and the exact home project, task, workspace, target
project and `access: "read"`. AQ verifies the stored selected scope and current
target revision. The returned approval and command audit identify the actual
decision, revision, owner and scope. An identical retry returns the same source
view and approval without another reapproval audit. A later target revision
requires a fresh question. Repository, binding-generation and access changes
remain refused.

Reapproving an approved read share refreshes it: AQ re-resolves the target's
current configured head (the main sync head with its retention, through the
same path a new `task.workspace.request` uses), records it in
`task_workspace_retained_bases`, and moves the share's `project_revision` and
`commit_oid` together. This also applies when the share already sits at the
current target revision but its commit is older than the head. The audit
records `previous_commit_oid` and `commit_oid`. The task's next offer and
launch mount the new commit at `/aq/projects/<target project id>`. A
reapproval audited before commit refresh existed did not move the commit, so
the same answered decision can refresh that share once more.

The same answered choice also approves a pending expansion request. When the
task is held on `workspace_expansion_approval_pending` and its source request
for the target is pending at the scope's `target_project_revision`, with the
current repository, binding generation and the scope's read access,
`workspace.binding.reapprove` with that scope sets the request to approved,
keeps its pinned commit and audits the decision as the authority. The task
then wakes on `workspace_request_approved`. A pending request for write
access, at another target revision or for another task is refused with a
409 naming the mismatch, or 403 when the decision does not match.

Choosing a denial option, free-text assent, an unanswered decision, a stale
revision or another task's decision cannot authorize this operation. Explicit
exact approval JSON remains supported for existing callers; a selected
choice's display label is never parsed as authorization JSON.

## Read access granted by a supervisor

Setting `global.supervisor_limits.read_grants_enabled` (0 or 1, default 0,
written by the owner) lets read-only access between projects be answered
without an owner question. With it set to 1, a global supervisor or the owner
calls `workspace.binding.reapprove` with the same home project, task,
workspace, target project and `access: "read"`, and no `decision_id` or
`decision_revision`. AQ approves the pending request, or refreshes the
approved share, at the target's current revision; the target's sharing policy
still decides whether the home project may request it. The audit row records
the caller and a null decision. Write access always needs the answered owner
decision.

## Historical Provider records decision

The supplied report describes decision
`6c592f43-4e66-5ddc-adc5-d9f94684c078`, answered at revision `2` with option
`c1`, whose decision row has `task_id = null` and only a display-string answer.
The intended task was Dashboard Provider records
`964fcef5-c992-4cbd-b93e-84f558716ee5`, with read-only AQ Server current main.
These identifiers and that prose do not prove all authorization dimensions.

No authoritative immutable records proving that decision revision's exact
home project, task, workspace, target project, target binding revision and
access were supplied in this checkout. Repository references to the Dashboard
task concern its API contract, not the owner's authorization. The existing
row therefore cannot support reapproval with the evidence available here.
There is no automatic backfill, inference from labels or task-null bypass.
No production records were read and no live mutation or owner answer was made.

The remaining action is for the supervisor to read the current retained
binding scope, ask a **new task-scoped** `question.ask` for the Dashboard task
with `workspace_approval` attached to the read-only option and the current AQ
Server binding revision, have the actual owner select that option through the
normal workflow, then call `workspace.binding.reapprove` with the new decision
ID and answered revision. Preserve the old decision unchanged. This code change
does not itself approve or unblock the production task.
