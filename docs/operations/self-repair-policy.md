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
  "Changed nothing" compares the pushed head with the report's `started_head`
  (the head after the worker's own merge of main), else the lease.
  `task.work` shows `last_closure`. (main)
- A provider limit makes the provider account unavailable, not the task
  retried. A result report with `provider_limit` (optionally `reset_at_ms`)
  settles as `provider_limited`, with or without turns: not charged, not sent
  to delivery, nothing added to the streak, and what it pushed stays on the
  task branch. Table `provider_account_limits` keeps the account's
  `unavailable_until_ms`: the provider's reset, else now plus
  `global.selection_defaults.provider_limit_recheck_ms` (default 15 minutes,
  0 is off). Selection sees the account's credentials as switched off until
  then, so work goes to another account or waits, and the account is offered
  again by itself. Running attempts on the account are not touched. The
  project supervisor is told once per limit.
- A granted launch the worker closes before the agent starts reports its own
  error on the same `POST /v2/worker/launch-failure`; the server keeps it
  (`profiled_launch_errors`) for the closure's settlement and for
  `last_closure` (`launch_closed`). An offer or preparation window that runs
  out keeps how far the worker had come as its closure's detail.
- Launch health belongs to the node and harness, not the task. Table
  `node_harness_launch_health` counts launch failures in a row per node and
  harness. At `global.selection_defaults.launch_failure_streak_limit`
  (default 3, 0 is off) the pair gets one offer at a time, spaced by
  `launch_retry_backoff`, and selection records `node_harness_launch_failing`.
  The task is never held. The first agent turn the server observes on the
  pair, a new boot or a new worker build resets the count. An admission race
  (stage `admission_race` or `admission_race_exhausted`), a transport error,
  low sandbox disk and a provider limit add nothing to it. The project
  supervisor is told once per streak, with the last error. (merging, S5)
- The never-granted hold ends by itself on a node boot, a worker build change
  or a task change. Launches that failed after their grant count toward the
  same bound (`max_never_granted_offers`) once their task claim is released
  (so the failed launch always frees its node), and the hold's comment lists
  the distinct errors. (main)
- Running agents survive a worker service restart. The worker re-adopts them
  through `/v2/worker/readopt` and keeps renewing their permits; accepted
  offers and results are resent through a server outage. The execution
  profile's `worker_absence_ms` bounds how long a permit outlives a missing
  worker (0 means until the grant deadline). (worker side main, aq-worker#333;
  server side merging, S8)

## 2. The agent owns its result until it lands

Conflicts, failed checks and queue ejections go back to it, and it can merge
main, run CI and read the logs itself.

- The delivery text (library playbook `delivery`) sends a conflict back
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
  criteria, its dependencies and their states, its workspace grants (repositories
  and their pinned commits, services), comments marked as input, and answered
  questions. A status note is not input. (merging, S4)
- The delivery document's "When the agent needs input": if the input changed
  since the attempt started, the result goes back as `new_input`; if not, it
  is held once as `needs_input` and the supervisor is told. It is never sent
  back for an identical run. (merging, S4)
- The developer, tester and writer roles state assumptions and keep going.
  They report `Outcome: blocked` only for a decision only a person can make.
  (Settings text below)
- A pending owner question parks its task (`owner_question_pending`); the
  answer ends the hold. (main)
- The routing text does not send human-only work to a sandbox. (Text below)

## 4. Holds clear themselves

Every hold names the event that ends it. A person is needed only for a real
decision: widening scope, crossing projects or something irreversible.
"Retry", "CI failed", "conflict" and "no changes" are never decisions.

- Every task hold records what ends it in `task_holds.ends_on`: `new_attempt`,
  `limit_or_input` (a retry-budget hold ends on new input, or once its count
  is under Setting `max_attempts`; a change of the stored value alone ends
  nothing), `setting` (the cost budget's Setting changed), `input` (a Graph
  edit, a comment marked as input, an answer, a workspace grant),
  `fleet_or_input`, or `command` (`task.resume`). The scheduler re-checks each
  ready task's hold and ends it when its event has happened. `task.work` shows
  the ending in words. (main)
- `task.pause` and `task.resume` hold one task; a running attempt continues.
  (main)
- A held delivery result has no timer. The server stores the digest of its
  facts (`delivery_decisions.facts_digest`) and announces it again when its
  pull request, checks, task input or pending question change, at most once
  per `decision_repeat_ms`. A `returns_exhausted` result is also announced once
  its count is under `max_returns`. New input since the result's attempt was
  offered makes `work.read` report `returns` 0, once per input. `task.retry` on a held result re-runs delivery and
  starts no agent. Hold expiry, `task.hold.extend` and both owner-gated hold
  lists are deleted. (merging, S4)
- The shipped supervisor role texts say which questions reach the owner.

## 5. Agents unstick themselves

Inside their task they can merge main, run CI, read logs and read retained
branches and dependency sources. To ask something, they ask in the session and
wait. Requests for data go to the supervisor chain, not the owner.

- The role texts tell the agent to ask with `aq question ask`, wait in the
  session with `aq question wait`, and send data requests to its supervisor
  with `aq message send --to supervisor`. (Settings text below)
- `project.<id>.sandbox_check` lists the project's own check commands. The
  startup text says "Before handing back, run: …". A node gets the project's
  tasks only after it passes those commands in a sandbox: a row in
  `node_project_qualifications` for the node, project and harness on its
  current boot and worker build. Until then the task records
  `node_not_qualified` with the output. A failure runs again when main or the
  sandbox setup changes. This replaces the hand-edited
  `[projects.hosted_git_postgres_nodes]` map. (worker side main,
  aq-worker#334; server side merging, S9)
- Processes under the harness have OOM score 1000, so a heavy build is killed
  and the agent reads the failure. (main, aq-worker#332)
- Failed-check excerpts reach the agent (rule 2). (main)
- Not yet: fetching a fresh main, task branches and dependency sources (S7b,
  todo); running CI from the sandbox (S7c, todo).

## 6. Supervisors narrow, the owner widens

A supervisor may narrow a task's criteria within its scope, as long as the
change can be undone. Each dropped promise becomes a ticket and the owner gets
a notice. Only a choice that widens scope reaches the owner.

- The shipped project and global supervisor role texts state this. It uses commands that exist: `task.edit`, `task.create`,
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

The delivery and routing texts are not Settings. Each is one library
playbook (`delivery`, `routing`): change its text with `playbook.library.edit`,
then compile it with `playbook.library.compile`. A saved text decides nothing
until a compile of it is the active run, so a rule is in force only when the
active run contains it. `playbook.library.list` shows `edited` for a text that
is newer than its active run, and the supervisor digest names it. When a new
delivery artifact becomes active, delivery announces each held result of the
project once more, and the new text decides it.

The supervisor role texts ship with the server
(`crates/aq-supervisor-host/src/session/project_role.txt` and
`global_role.txt`). `global.documents.project_supervisor` and
`global.documents.global_supervisor` hold only what this installation adds:
the text is appended to the shipped role, and wins where the two differ. Rules
every installation needs belong in the shipped files. A supervisor reads the
result at its next start or renewal.

The role texts of `global.roles.*` are Settings. The changes below were made
to the live texts of 2026-12-19.

| File | Setting |
| --- | --- |
| `role_developer.md` | `global.roles.developer` |
| `role_tester.md` | `global.roles.tester` |
| `role_writer.md` | `global.roles.writer` |

The bundled `crates/aq-profiles/defaults/roles/developer.md` has the same
edit.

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

### Routing (library playbook `routing`)

Section before "## Select among eligible candidates":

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
