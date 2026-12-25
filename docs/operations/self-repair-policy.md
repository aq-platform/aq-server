# Self-repair policy: the rules and where each is enforced

AQ retries work only for reasons that have to do with the work. These seven
rules replace hold timers, return caps, owner-gated holds, retry budgets
charged for platform failures and per-case recovery code. Each rule below
names the code, Setting or text that enforces it. A rule with no entry here is
not enforced.

Two kinds of text decide policy, and they are changed differently:

- **Playbook texts** (`delivery`, `routing`, `checks`). Each is one playbook
  in the library. Change it with `playbook.library.edit` and put it in force
  with `playbook.library.compile`. A saved text decides nothing until a
  compile of it is the active run. `playbook.library.list` shows `edited`
  for a text that is newer than its active run, and the supervisor digest
  names it ("Playbook edits not in force"). When a new delivery artifact
  becomes active, delivery announces each held result once more and the new
  text decides it. The defaults a new installation starts with are in
  `crates/aq-playbook-authoring/defaults/`.
- **Role texts.** The supervisor roles ship with the server
  (`crates/aq-supervisor-host/src/session/project_role.txt` and
  `global_role.txt`). `global.documents.project_supervisor` and
  `global.documents.global_supervisor` hold only what an installation adds:
  the text is appended to the shipped role and wins where the two differ. The
  agent roles are the Settings `global.roles.*`, with defaults in
  `crates/aq-profiles/defaults/roles/`.

## 1. Only real work counts

An attempt starts at the agent's first turn. When the platform fails, the
platform pays: the task's budget is never charged.

- A worker reports a failed launch on `POST /v2/worker/launch-failure` with
  its stage and error. The server closes the attempt as `worker_declined`,
  keeps the error, and frees the task in the same step. `attempt.show` and
  `task.work` (`last_closure`) show it.
- Stopped and result reports carry `agent_turns`, counted from the harness
  transcript. A result with no turn, no source receipt and no moved branch
  head settles as `launch_failed`: not charged to `max_attempts`, not sent to
  delivery, no return counted, offered again. "No moved branch head" compares
  with the report's `started_head` (the head after the worker's own merge of
  main), else with the lease.
- A provider limit makes the provider account unavailable; the task is not
  retried on it. A result report with `provider_limit` (optionally
  `reset_at_ms`) settles as `provider_limited`, with or without turns: not
  charged, not sent to delivery, nothing added to the streak, and what it
  pushed stays on the task branch. `provider_account_limits` keeps the account
  out of selection until the provider's reset, else for
  `global.selection_defaults.provider_limit_recheck_ms` (default 15 minutes; 0
  is off, and then a limit without a reset is offered again at once). Then the
  account is offered again by itself. Running attempts on it are not touched.
  The project supervisor is told once per limit.
- A granted launch that the worker closes before the agent starts reports its
  error on the same `POST /v2/worker/launch-failure`. The server keeps it
  (`profiled_launch_errors`) for the closure and for `last_closure`
  (`launch_closed`). An offer or preparation window that runs out keeps how far
  the worker had come as its closure's detail.
- Launch health belongs to the node and harness, not the task
  (`node_harness_launch_health`). After
  `global.selection_defaults.launch_failure_streak_limit` failures in a row (0
  is off) the pair gets one offer at a time, spaced by `launch_retry_backoff`,
  and selection records `node_harness_launch_failing`. The task is not held.
  The project supervisor gets one mail per streak, with the last error. An
  attempt's first turn after the latest failure, a new boot or a new worker
  build ends the streak. An admission race, a transport error, low sandbox disk
  and a provider limit add nothing to it.
- The hold `never_granted_retry_bound_exhausted` (Setting
  `max_never_granted_offers`) ends by itself when a node's boot or worker
  build changes or the task's input changes. Launches that failed after their
  grant count toward the same bound once their task claim is released, and the
  hold's comment lists the distinct errors.
- Running agents survive a worker service restart: the worker re-adopts them
  on `POST /v2/worker/readopt` and keeps renewing their permits, and it
  resends accepted offers and results through a server outage. An execution
  profile's `worker_absence_ms` bounds how long a permit outlives a missing
  worker (0 means until the grant deadline).

## 2. The agent owns its result until it lands

Conflicts, failed checks and merge-queue ejections go back to the same task
and branch, and the agent can merge main, run CI and read the logs itself.

- The delivery text sends a conflict or failed checks back only after it has
  refreshed the branch from the default branch and rerun the failed checks
  once (its landing rule and its section "Send back").
- A return is counted against `project.<id>.delivery.max_returns` (0 is no
  limit); a return for new input is not counted. At the limit the result is
  held as `returns_exhausted` and the supervisor is told.
- A failed check comes back with an excerpt for any language: the first
  failing step, error lines with context and the step's tail
  (`crates/aq-delivery/src/github/log_excerpt.rs`), at most
  `global.delivery_limits.check_log_bytes`.
- The worker pushes each commit the agent records to the task branch.
- Inside the sandbox, `POST /v1/agent/workspace/fetch` refreshes main or a
  task branch, and the agent starts the `checks` playbook to run the
  project's required checks on its branch before it hands in. `checks` stops
  after `project.<id>.delivery.max_check_runs` runs (0 is no limit).
- A migration has no final number until it lands. Delivery numbers it after
  main's newest (`branch.renumber_migrations`, when the project's
  `delivery.renumber_migrations` is true), and a pull request's CI jobs do the
  same in their own checkout, so main taking the number first fails no check.

## 3. Blocked means a stated need

No new input, no new attempt. The task wakes when the need is met.

- `work.read` reports `stated_outcome` (the agent's last `Outcome:` line),
  `agent_turns`, `input_revision`, `attempt_input_revision` and
  `pending_question`. The input revision is a digest of the task's text and
  criteria, its dependencies and their states, its workspace grants, comments
  marked as input, and answered questions. A comment that is a status note is
  not input.
- The delivery text ("A result needs input"): when the input changed since the
  attempt started, the result goes back as `new_input`; when it did not, the
  result is held once as `needs_input` and the supervisor is told. It is never
  sent back for an identical run.
- The developer, tester and writer roles state their assumption and keep
  going. They ask a person with `aq question ask` and wait with `aq question
  wait`, and report `Outcome: blocked` only while that decision is missing. A
  criterion only delivery can meet (hosted CI, merged, deployed) is reported
  as pending and blocks nothing.
- A pending owner question parks its task (`owner_question_pending`); the
  answer ends the hold.
- Work only a person can do is not routed to a sandbox. That is a rule of the
  routing text an installation writes (a section that reports such a task
  with `work.unroutable`); the default routing text does not carry it.

## 4. Holds clear themselves

Every hold names the event that ends it. A person is needed only for a real
decision: widening scope, crossing projects or something that cannot be
undone. "Retry", "CI failed", "conflict" and "no changes" are never decisions.

- Every task hold records what ends it in `task_holds.ends_on`: a new attempt,
  a Setting, the task's input (an edit of its text, criteria or dependencies,
  a comment marked as input, an answered question, a workspace grant), a
  limit or the input (a retry-budget hold ends on new input or once its count
  is under `max_attempts`, never on a change of the stored value alone), the
  fleet or the input, a moved branch, or a command (`task.resume`). The
  scheduler re-checks each ready task's hold and ends it
  when its event has happened. `task.work` and the hold's system comment say
  the ending in words (`crates/aq-machine-control/src/holds.rs`).
- `task.pause` and `task.resume` hold one task, with a reason; a running
  attempt continues.
- A held delivery result has no timer. The server stores the digest of its
  facts (`delivery_decisions.facts_digest`) and announces the result again
  when its pull request, checks, task input or pending question change, at
  most once per `global.delivery_limits.decision_repeat_ms`. A
  `returns_exhausted` result is also announced once its count is under
  `max_returns`. `task.retry` on a held result runs delivery again and starts
  no agent.
- A stopped attempt that owes a push holds its task as `source_push_owed`
  until its task branch moves. A cancelled or node-interrupted run that never
  gets a source receipt is given up after
  `global.delivery_limits.source_reconcile_ms` (0 never gives it up), and the
  task is free again.

## 5. Agents unstick themselves

Inside their task, agents merge main, run CI, read logs and read the branches
and dependency sources their grant names. To ask something, they ask in the
session and wait. Requests for data go to the supervisor chain, not the owner.

- The role texts tell the agent to ask with `aq question ask`, wait with `aq
  question wait`, and send data requests to its supervisor with `aq message
  send --to supervisor`.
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
  failure streak of the node and harness. An empty list qualifies every node.
- The size of both lists is held to
  `global.playbooks.sandbox_check_max_commands` and
  `sandbox_check_max_command_bytes`.
- Everything the harness starts has the highest OOM score, so the kernel kills
  a heavy build and the agent reads the failure.
- Fetching, the `checks` playbook and failed-check excerpts are under rule 2.

## 6. Supervisors narrow, the owner widens

A supervisor may narrow a task's criteria within its scope when the change
can be undone. Each dropped promise becomes a task and the owner gets a
notice. Only a choice that widens scope reaches the owner.

- The shipped project and global supervisor role texts state this. It uses
  `task.edit`, `task.create`, `supervisor.post` for the notice, and
  `question.ask` or `supervisor.owner_escalate` for a real choice.
- An edit changes the task's input revision, so a narrowed task goes back to
  its agent as new input (rule 3).
- Task filing: `skills/aq-tasks/SKILL.md` ("Acceptance criteria an agent can
  meet") holds the four rules: criteria an agent can show in its sandbox, each
  naming its interface, never "CI passes on the exact revision", "merged",
  "deployed" or "verified live", and work in another project filed there with
  a dependency edge.

## 7. AQ repairs itself

A supervisor can diagnose a fault in AQ, fix it, ship it and roll it. A
repeated failure stops repeating and becomes one fix task.

- The global supervisor ships a merged server fix with `server.deploy` and
  reloads the server with `server.restart` (Settings
  `global.supervisor_limits.server_deploy_enabled` and
  `server_restart_enabled`; [host-control.md](host-control.md)). A commit that
  `server.release_checks` reports `ready_to_deploy` is deployed without
  asking, and the owner gets a notice afterwards (`global_role.txt`).
- `server.status` returns the deployed commit and a failed build's log tail;
  `platform.diagnostics` reads the server's own logs; `host.exec` runs a
  command on the host (`host_exec_enabled`; [host-exec.md](host-exec.md)).
