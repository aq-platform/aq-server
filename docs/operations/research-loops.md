# Research loops

A research loop is a playbook policy that runs unattended: the policy decides
what to try, AQ tasks do the work, and the server keeps the scores. One run of
the policy is one round. Every stage of a round (plan, run and score, review)
is one batch of tasks that the server creates in one operation. The policy
starts a batch, waits for it with a timeout it states itself, and decides
what follows. The server gives stage names, scores and stop rules no meaning
of its own; all of that is in the policy.

Everything here needs a server built with the `research_loops` feature (host
catalog 2.11.0). Read the sections in order for a first loop; the checklist at
the end repeats the steps for a run of 20 agents.

## 1. The one-time vault change

A research project delivers no pull requests. Its results are the commits
its tasks push to `refs/heads/aq/<task-id>`, so its tasks settle under the
default completion policy with delivery `not_required`.

Add one definition body for it to the vault's
`[profiled_execution]` section, beside the existing bodies. The body must be
exactly these bytes, and the artifact digest is the SHA-256 of them:

```toml
[[profiled_execution.definition_bodies]]
kind = "definition"
body = '{"schema_version":1,"kind":"aq.default-completion.v1","delivery":"not_required"}'
artifact = {id = "research-completion-policy", version = "1", digest = "sha256:<hex of the body's SHA-256>"}
```

Name that artifact as the validation policy of the research project's
expected outcome, where the delivery-required body is named for the other
projects. A changed body needs a new `version`; the server refuses changed
bytes under an old one. In an installation that has run the provider config
cutover ([automated deploy](automated-deploy.md)), definition bodies are
imported records: add the body through that import path instead.

Until stored entries cover everything a research project needs, also add one
execution entry per research project (see
[Binding a project](profile-catalogs.md#binding-a-project)):

```toml
[[profiled_execution.projects]]
project_id = "…"
enabled = true
priority = 0
source = {kind = "named_ref", reference = "refs/heads/main"}
retention_handle = "…"
```

Raise `[profiled_execution] revision` by one and restart the server.

## 2. Creating the project

Create the project and its repository with `project.create`. It creates the
repository, seeds its default branch, and binds the project as
`project.onboard` does. For a project whose binding you already have (copied
from `project.show` of another research project), create it with
`project.set` at `expected_revision` 0 instead. Edit a binding later with
`settings.set project.<id>.binding`.

The vault entry in section 1 can instead be given at run time with
`project.execution.set`. The owner or the global supervisor can run it for a
bound project. The project also needs an enabled binding, a retained starting
source, runtime qualifications and terminal protection. Use delivery
`not_required` and retain the commit or named ref that tasks start from.
Supply the retention handle with the entry. For example, save this params
object as `project-execution.json` and substitute the project's own values:

```json
{
  "project_id": "00000000-0000-0000-0000-000000000001",
  "enabled": true,
  "priority": 0,
  "source": {"kind": "named_ref", "reference": "refs/heads/main"},
  "retention_handle": "00000000-0000-0000-0000-000000000002"
}
```

```sh
aq run project.execution.set --params-file project-execution.json
```

The entry applies to scheduling once the command succeeds and persists across
restarts. It takes precedence over the same project's vault entry. Runtime
edits use a project-local policy revision, so other projects keep their
existing policy artifact references. The Settings limit defaults to 128
distinct profiled projects across the vault and stored entries.

## 3. Registering the policy source

The policy is a registered playbook source. Register it with
`playbook.source.register` and name the four research commands and the round
event. These names are fixed at registration. A later edit of the Markdown,
including one the loop makes itself, cannot add a command or an event;
authoring refuses a draft that uses one.

```json
{
  "id": "research-parser",
  "binding": "aq.research.parser",
  "purpose": "Run a research loop that makes the parser faster",
  "markdown": "…the policy's Markdown…",
  "commands": ["research.batch.start", "research.round.start",
               "research.loop.stop", "research.policy.revise"],
  "events": ["aq.research.round_started"]
}
```

```sh
aq run playbook.source.register --params-file research-source.json
aq playbook source show --source-id research-parser
```

Registration starts authoring. Wait until the source shows a playbook in
effect. On a server built with `scoped_playbooks`, a project's playbooks are
activated by role. A research project has no delivery of its own, so it runs
its policy in the delivery role: set `project.<project-id>.playbooks.delivery`
to the source's ID with `settings.set` (spec 0023).

`aq.research.round_started` reaches every policy that triggers on it. The
policy therefore names its own project and does nothing for a round of
another project. A command that names a loop of another project is refused
`loop_not_found`.

## 4. Writing a policy

Write the policy as states. Each stage takes two states:

1. Start a batch with `research.batch.start`. It answers `accepted` with one
   handle for the whole batch, however many tasks the batch holds. It is
   refused at once (`refused`, with `loop_stopped`, `batch_open`,
   `invalid_spec` or `items_unreadable`) when it cannot start. Give the
   batch a `deadline_ms` (1 second to 7 days).
2. Wait for it with a `join` on that handle. Set a deadline a little longer
   than the batch's own. The batch finishes once, when all its tasks are
   terminal or at its deadline, whichever comes first. At the deadline, its
   unfinished tasks are cancelled. The join then completes `finished` or
   `timed_out`, both with the same output: `{batch, tasks, dropped,
   finished, failed, cancelled, unscored, top: [{task, score}], round,
   best_score, best_task, rounds_since_improvement}`. The join's own
   `timeout` edge is taken only when no answer came at all.

Then decide: start the next stage, start the next round with
`research.round.start`, or stop with `research.loop.stop {loop, reason}`.
`research.policy.revise {loop, review_task}` submits a review task's
proposed policy as the source's next revision. It answers
`completed {submitted}` and does not wait for authoring. The next round runs
whichever playbook is in effect when its event is admitted.

A batch's input:

- `loop`, from the round event; `batch`, a name unique within the run;
  `stage`, a label the server keeps but does not interpret.
- `run` and, for a scored stage, `score`: task templates `{title, body,
  acceptance_criteria, role?, labels?}`. `{{item}}` in a run template is
  replaced by the item; `{{run_task}}` in a score template is replaced by the
  run task's ID. Every run task gets its own score task.
- `items_from` with `max_items`: the items come from a task's output file, or
  from a batch's tasks' (the `batch` a join returned). Items past `max_items`
  are dropped and counted in `dropped`. The server applies no cap of its own.
- `base_task`: the task whose pushed commit the batch's tasks start from,
  such as `top.0.task` of the run stage.

Scores reach the playbook in millionths: score × 1 000 000, rounded, as an
integer. Compare them with `lt`. `best_score`, `best_task` and
`rounds_since_improvement` are the loop's, after every scored batch. A
scored batch whose best run is not better than the loop's best adds one to
`rounds_since_improvement`, and so does a scored batch with no scored run.
The direction given to `research.loop.start` decides what "better" means.

Playbook limits that matter:

- `max_duration_ms` bounds the whole run, by default 24 hours. A join's
  `deadline_ms` must not exceed it. Every wait and join deadline on one way
  through the run, added up, must stay below it too. Authoring refuses a
  draft whose waits reach it (`deadline`). To wait longer, the Markdown must
  ask for a longer run.
- `max_children` (default 100) bounds a join's members. A policy joins one
  handle per stage, so it is never near the limit, whatever the batch size.

The worked example is
`crates/aq-server/tests/it_playbook/fixtures/research-policy`: its
`source.md` is the Markdown an owner writes, and `draft.json` and `cases/`
are what authoring produces from it. It plans up to 20 ideas, runs and
scores them with a 30-minute run stage (the join waits 35 minutes), reviews
the best run, and stops at a score of 2.0 or after three rounds without
improvement. The test `research_loop::example` keeps it compiling and
passing its cases.

## 5. What bounds a loop

There is no research budget. A batch only creates tasks. The existing task
execution system decides when they run, under the Settings that bound every
project:

- The agent limits on the Agents tab: each worker node's `max_agents`
  ([multi-agent nodes](multi-agent-nodes.md)). Zero pauses a node's
  admissions.
- The project's ceilings and execution entry (its binding's ceilings, the
  entry's `enabled` and `priority`). Disabling the entry stops new attempts
  for the project.

The loop cannot change these. No playbook command writes Settings, and a
policy revision cannot add a command. A batch of 40 run tasks on a
20-agent installation runs 20 at a time. Set the run stage's deadline for
that.

## 6. Starting a loop

Start the loop with `research.loop.start`. The owner and the global
supervisor may run it, and so may a project supervisor for its own project.
A project supervisor of another project is refused. `direction` is
`higher_is_better` or `lower_is_better`.

```json
{
  "project_id": "00000000-0000-0000-0000-000000000001",
  "source_id": "research-parser",
  "direction": "higher_is_better"
}
```

```sh
aq run research.loop.start --params-file research-loop.json
```

It answers `{loop}` and starts round 1. The playbook driver sends
`aq.research.round_started` with `{project, loop, round, best_score,
best_task, rounds_since_improvement}`, and that starts one run of the policy.
One run is one round. The policy starts the next round with
`research.round.start`, which is refused `loop_stopped` once the loop has
stopped. One loop runs per project at a time; a second start while one runs
is refused as a conflict.

## 7. Reading loop state

- Each round is one playbook run of the policy:
  `aq playbook inspection runs --project-id "$project_id"`, then
  `aq playbook inspection run --run-id "$run_id" --project-id "$project_id"`.
  A run's steps show every batch's join output: counts, `top`, the round and
  the loop's best score.
- Each batch's tasks are ordinary tasks of the project. Their results are
  the commits they pushed on `refs/heads/aq/<task-id>`.
- The server's record is the tables `research_loops` (state, round, best
  score and task, rounds since improvement), `research_batches` and
  `research_tasks` (each task's state and accepted score). There is no owner
  command that reads them yet; an operator reads them with `psql` and only
  reads them.

## 8. Stopping

The policy stops its loop with `research.loop.stop`. A stopped loop refuses
new rounds and new batches, and batches already open still finish at their
deadline.

There is no owner command that stops a loop yet. To stop one from outside:

- Edit the policy (`playbook.source.edit`) so that it stops: for example, a
  first state that calls `research.loop.stop`. The round in progress finishes
  under the old policy. The next round runs the new one and stops the loop.
- To stop the work sooner, disable the project's execution entry (section 2)
  or set the nodes' `max_agents` to zero. Open batches then reach their
  deadline and the round goes on to the stopping policy.
- Do not cancel the round's run (`playbook.run.cancel`) to stop a loop. A
  cancelled run starts no next round, but the loop's record stays `running`
  and nothing can stop it any more: no later round runs a policy, and
  `research.loop.start` for the project is refused as long as it runs.

## 9. The output file

A research task reports through one file in the commit it pushes:
`.aq/research/output.json`. The server reads it through aq-git, at most
1 MiB. It is one JSON object, and fields other than the ones below are
ignored. Agents use no new commands. Write each task's acceptance criteria
so that it pushes the file.

| Task | Writes | The server |
| --- | --- | --- |
| Plan | `{"items": [ … ]}`, any JSON values | gives each item to a run task of a batch with `items_from` naming the plan task or batch |
| Score | `{"score": <finite number>}` | keeps the score for the run task it was created for; scores from any other task are ignored |
| Review | `{"policy": "<the whole policy Markdown>"}`, or no `policy` field | `research.policy.revise` submits it as the source's next revision; without one it answers `submitted: false` |

A run task's own output is free: the score task reads its commit. A task with
no pushed commit, no file, a file over 1 MiB or a field of the wrong type
counts as having written nothing. For a score task, that leaves its run
unscored. For a plan task, a batch that takes items from it is refused
`items_unreadable`.

## 10. Checklist: the first run with 20 agents

- [ ] The server is built with `research_loops` (and the same flags as the
      workers it serves).
- [ ] The vault has the `research-completion-policy` body and the project's
      execution entry, or the entry was set with `project.execution.set`.
      `[profiled_execution] revision` was raised and the server restarted.
- [ ] The project exists (`project.create` or `project.set`), and its
      binding is enabled with the role and level the tasks should use.
- [ ] The Agents tab shows 20 agent slots across the nodes the project may
      use (`max_agents` summed). Provider and machine limits allow 20 agents
      at once.
- [ ] The policy source is registered with the four research commands and
      `aq.research.round_started`, names this project, and shows a playbook
      in effect. On a scoped build, `project.<id>.playbooks.delivery` names
      it.
- [ ] The policy's run stage uses `max_items` 20, a literal `deadline_ms`
      (30 minutes in the example), and a join deadline a little longer. The
      deadlines on every way through a round add up to less than
      `max_duration_ms`.
- [ ] Each template's acceptance criteria tell the task to push
      `.aq/research/output.json`.
- [ ] `research.loop.start` answered `{loop}`. Within a few driver passes, a
      run of the policy appears in `playbook inspection runs` and the plan
      task is created.
- [ ] After the plan, the run stage holds at most 20 run tasks and 20 score
      tasks, and `dropped` counts the rest.
- [ ] After the round, the run's join output shows `top`, the counts and the
      round. The policy either started round 2 or stopped the loop with its
      reason.
