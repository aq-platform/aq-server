# Self-repair policy: the six rules

The retry RCA of 2026-12-19 found that AQ retried work for reasons that had
nothing to do with the work: launches that never reached an agent, blocked
results relaunched with nothing new, holds that waited on a timer or a person.
These six rules replace hold-expiry timers, return caps that reset on every
override, owner-gated holds, retry budgets charged for platform failures, and
per-case recovery code. Each rule names where AQ enforces it.

State of each mechanism on 2026-12-19: **main** is merged; **merging** is
reviewed and in the merge queue (unit name in brackets); **todo** is not built
yet.

## 1. Only real work counts

An attempt starts at the agent's first turn. When the platform fails, the
platform pays: the task's budget is never charged.

- A worker reports a failed launch at once on `POST /v2/worker/launch-failure`
  with its stage and error. The server closes the attempt as `worker_declined`
  and keeps the error, and the task is free in the same step. A result with
  `agent_turns == 0` settles as `launch_failed`: not charged to
  `max_attempts`, not sent to delivery, no return counted, offered again.
  `task.work` shows `last_closure`. (main)
- Launch health belongs to the node and harness, not the task. Table
  `node_harness_launch_health` counts launch failures in a row per node and
  harness. At `global.selection_defaults.launch_failure_streak_limit`
  (default 3, 0 is off) the pair gets one offer at a time, spaced by
  `launch_retry_backoff`, and selection records `node_harness_launch_failing`.
  The task is never held. A success, a new boot or a new worker build resets
  the count. The project supervisor is told once per streak, with the last
  error. (merging, S5)
- The never-granted hold ends by itself on a node boot, a worker build change
  or a task change. (main)
- Running agents survive a worker service restart. The worker re-adopts them
  through `/v2/worker/readopt` and keeps renewing their permits; accepted
  offers and results are resent through a server outage. The execution
  profile's `worker_absence_ms` bounds how long a permit outlives a missing
  worker (0 means until the grant deadline). (worker side main, aq-worker#333;
  server side merging, S8)

## 2. The agent owns its result until it lands

Conflicts, failed checks and queue ejections go back to it, and it can merge
main, run CI and read the logs itself.

- The delivery document (`global.documents.delivery`) sends a conflict back
  as `merge_conflict` and failed checks or a merge-queue ejection as
  `checks_failed`, both with `update_from_main`, to the same task and branch.
  (merging, S4)
- A failed check comes back with a useful excerpt for any language: the first
  failing Actions step, error lines with context and the step's tail, capped
  at `global.delivery_limits.check_log_bytes`. (main)
- Per-project limits are Settings: `project.<id>.delivery.max_returns`
  (default 3) and `project.<id>.delivery.max_check_runs` (default 5); 0 is no
  limit. `work.read` returns both in `project_facts`, and the delivery
  document reads `max_returns` instead of a fixed three. (main)
- The worker pushes each recorded commit to the task branch. (main,
  aq-worker#331)
- Not yet: a fresh main and task branches inside the sandbox (S7b, todo);
  agent-started CI runs, a check rerun, and `max_check_runs` in use (S7c,
  todo). Until S7c, a head whose checks already failed is held as
  `returns_exhausted`.

## 3. Blocked means a stated need

No new input, no new attempt. The task wakes when the need is met.

- `work.read` reports `stated_outcome` (the agent's last `Outcome:` line),
  `agent_turns`, `input_revision`, `attempt_input_revision` and
  `pending_question`. The input revision is a digest of the task text and
  criteria, its dependencies and their states, its workspace grants, comments
  by a person or supervisor, and answered questions. (merging, S4)
- The delivery document's "When the agent needs input": if the input changed
  since the attempt started, the result goes back as `new_input`; if not, it
  is held once as `needs_input` and the supervisor is told. It is never sent
  back for an identical run. (merging, S4)
- The developer, tester and writer roles state assumptions and keep going.
  They report `Outcome: blocked` only for a decision only a person can make.
  (Settings text below)
- A pending owner question parks its task (`owner_question_pending`); the
  answer ends the hold. (main)
- The routing document does not send human-only work to a sandbox. (Settings
  text below)

## 4. Holds clear themselves

Every hold names the event that ends it. A person is needed only for a real
decision: widening scope, crossing projects or something irreversible.
"Retry", "CI failed", "conflict" and "no changes" are never decisions.

- Every task hold records what ends it in `task_holds.ends_on`: `new_attempt`,
  `setting` (a budget hold ends when its Setting allows the count),
  `input` (a Graph edit, a person's or supervisor's comment, an answer),
  `fleet_or_input`, or `command` (`task.resume`). The scheduler re-checks each
  ready task's hold and ends it when its event has happened. `task.work` shows
  the ending in words. (main)
- `task.pause` and `task.resume` hold one task; a running attempt continues.
  (main)
- A held delivery result has no timer. The server stores the digest of its
  facts (`delivery_decisions.facts_digest`) and announces it again when its
  pull request, checks, task input or pending question change, at most once
  per `decision_repeat_ms`. `task.retry` on a held result re-runs delivery and
  starts no agent. Hold expiry, `task.hold.extend` and both owner-gated hold
  lists are deleted. (merging, S4)
- The supervisor documents say which questions reach the owner. (Settings
  text below)

## 5. Agents unstick themselves

Inside their task they can merge main, run CI, read logs and read retained
branches and dependency sources. To ask something, they ask in the session and
wait. Requests for data go to the supervisor chain, not the owner.

- The role texts tell the agent to ask with `aq question ask`, wait in the
  session with `aq question wait`, and send data requests to its supervisor
  with `aq message send --to supervisor`. (Settings text below)
- `project.<id>.sandbox_check` lists the project's own check commands. The
  startup text says "Before handing back, run: …". No node is gated on it.
- `project.<id>.node_check` lists commands that test the node only
  (toolchain, PostgreSQL, browser); it must not build or test main. A node
  gets the project's tasks only after it passes them in a sandbox: a row in
  `node_project_qualifications` for the node, project, harness and sandbox
  setup. A new boot, worker build or command list runs the check again, and
  the earlier pass stays valid until the node answers. A node with no pass
  records `node_not_qualified`, with the output once the check failed. A job
  the node cannot run, or one still running after
  `project.<id>.node_check_limit_secs` (default 600, 0 is no limit), is a
  failure with its reason. A failure runs again when main moves, the node
  reboots or updates, or either Setting changes. A pass ends the launch
  failure streak of the node and harness. This replaces the hand-edited
  `[projects.hosted_git_postgres_nodes]` map. (R16)
- Processes under the harness have OOM score 1000, so a heavy build is killed
  and the agent reads the failure. (main, aq-worker#332)
- Failed-check excerpts reach the agent (rule 2). (main)
- Not yet: fetching a fresh main, task branches and dependency sources (S7b,
  todo); running CI from the sandbox (S7c, todo).

## 6. Supervisors narrow, the owner widens

A supervisor may narrow a task's criteria within its scope, as long as the
change can be undone. Each dropped promise becomes a ticket and the owner gets
a notice. Only a choice that widens scope reaches the owner.

- The project and global supervisor documents state this (Settings text
  below). It uses commands that exist: `task.edit`, `task.create`,
  `supervisor.post` for the notice, and `question.ask` or
  `supervisor.owner_escalate` for a real choice.
- With S4, an edit changes the task's input revision, so a narrowed task goes
  back to its agent as new input instead of stranding its result.
- Task filing: `skills/aq-tasks/SKILL.md` ("Acceptance criteria an agent can
  meet") holds the four rules: criteria an agent can show in its sandbox, each
  naming its interface, never "CI passes on the exact revision", "merged",
  "deployed" or "verified live", and work in another project filed there with
  a dependency edge.

## Settings text to apply

The live documents are Settings in the database. The new texts are the live
texts of 2026-12-19 with the changes below. Apply them with the Settings commands (or
the dashboard) after the server with S4 is deployed, since the role texts
rely on `stated_outcome`.

| File | Setting |
| --- | --- |
| `project_supervisor.md` | `global.documents.project_supervisor` |
| `global_supervisor.md` | `global.documents.global_supervisor` |
| `role_developer.md` | `global.roles.developer` |
| `role_tester.md` | `global.roles.tester` |
| `role_writer.md` | `global.roles.writer` |
| `routing.md` | `global.documents.routing` |

The live global supervisor document is empty, so the compiled text runs. The
same edit is made to the compiled defaults in
`crates/aq-supervisor-host/src/session/global_role.txt` and `project_role.txt`
and to the bundled `crates/aq-profiles/defaults/roles/developer.md`, so
setting `global.documents.global_supervisor` is optional once this is
deployed.

### Project supervisor (`global.documents.project_supervisor`)

1. Old: "Escalate changes to owner requirements, permissions or human
   signoffs."
   New: "Ask the owner only for a choice that widens scope, crosses projects
   or cannot be undone, and for human signoffs."
2. Old: "- Change the task with task.edit when its own instructions make it
   fail, or end it with task.cancel when it should not be done."
   New: the same sentence, followed by "You may narrow a task's acceptance
   criteria inside this project when the change can be undone. File each
   dropped promise as its own task with task.create, and tell the owner with
   supervisor.post: a notice, not a question."
3. Old: "- Own each hold. Investigate, act and verify progress. Use
   supervisor.escalate only for decisions outside your authority."
   New: "- Own each hold. Investigate, act and verify progress. "Retry", "CI
   failed", "conflict" and "no changes" are never owner questions: handle
   them yourself. Answer agents' requests for data or access; pass what you
   cannot answer to the global supervisor with supervisor.escalate, never to
   the owner. Use supervisor.escalate only for decisions outside your
   authority. Only a choice that widens scope, crosses projects or cannot be
   undone becomes an owner question, asked with choices."

### Global supervisor (`global.documents.global_supervisor`)

Old: none. New paragraph before "For an existing owner decision, call
supervisor.owner_escalate …":

> Supervisors narrow, the owner widens. You or a project supervisor may narrow
> a task's acceptance criteria within your scope with task.edit when the
> change can be undone. File each dropped promise as its own task with
> task.create, and tell the owner with supervisor.post: a notice, not a
> question. Only a choice that widens scope, crosses projects or cannot be
> undone becomes an owner question, asked with choices. Requests for data or
> access from project supervisors and agents are yours to answer; never pass
> them to the owner. "Retry", "CI failed", "conflict" and "no changes" are
> never owner questions.

### Developer, tester and writer roles (`global.roles.*`)

1. Old: "If the task is unclear, or cannot be done as written, say so in your
   result and stop. Do not guess at a different task and do that one."
   New: "If the task is unclear, state your assumption in your result and
   keep going. Do not swap in a different task. If you need a decision only a
   person can make, ask it with `aq question ask` (the choices and the one you
   recommend) and wait for the answer in this session with `aq question
   wait`. For data or access you lack, ask your supervisor with `aq message
   send --to supervisor`. Report `Outcome: blocked` only when that person's
   decision is still missing, and name it."
2. Old: "List pending checks in Limits and mark unverified criteria as not
   met."
   New: "List pending checks in Limits. Report a criterion that only delivery
   can meet (hosted CI, merged, deployed) as pending; it never makes a result
   blocked. Mark other unverified criteria as not met."
3. Developer and tester only. Old: "`Criterion N: met|not met - <evidence>`"
   New: "`Criterion N: met|not met|pending - <evidence>`"

### Routing (`global.documents.routing`)

Old: none. New section before "## Select among eligible candidates":

> ## Work only a person can do
>
> A task whose acceptance criteria need a person or a host operator is not
> sandbox work: a sign-off, recruiting, a live operator run, a deploy, or a
> check on the running system. Do not route it. Report it unroutable
> (work.unroutable, reason code policy) with one sentence naming the step
> only a person can do. The project supervisor then splits the task or asks
> the owner a question with choices. A criterion that only delivery meets
> (hosted CI, merged) does not make a task human-only.

The routing playbook may call only `work.read`, `judgment.assess`,
`work.route` and `work.unroutable`, so it reports the task unroutable and
leaves the owner question to the supervisor.
