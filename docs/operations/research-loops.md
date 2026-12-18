# Research loop project execution

With the `research_loops` server feature, an owner or the global supervisor
can configure a bound research project with `project.execution.set`. The
project also needs an enabled binding, a retained starting source, and server
runtime qualifications and terminal protection. See the project binding
instructions for the vault and stored entry formats.
[Profile catalogs](profile-catalogs.md#binding-a-project)

For a project that runs without pull requests, use delivery `not_required`
and retain the commit or named ref that tasks should start from. Supply its
retention handle with the execution entry. For example, save this params
object as `project-execution.json` and substitute the project's own values.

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

The entry applies to subsequent scheduling once the command succeeds and
persists across restarts. It takes precedence over the same project's vault
entry. Runtime edits use a project-local policy revision, so other projects
keep their existing policy artifact references. The Settings limit defaults
to 128 distinct profiled projects across the vault and stored entries.

## Starting a loop

A registered playbook source whose document is the loop's policy runs the
loop: it is registered with the commands `research.batch.start`,
`research.round.start`, `research.loop.stop` and `research.policy.revise` and
the event `aq.research.round_started` (host catalog 2.11.0). Start the loop
with `research.loop.start`; the owner, the global supervisor and the
project's own supervisor may run it:

```json
{
  "project_id": "00000000-0000-0000-0000-000000000001",
  "source_id": "my-research-policy",
  "direction": "higher_is_better"
}
```

```sh
aq run research.loop.start --params-file research-loop.json
```

It answers `{loop}` and starts round 1: the playbook driver sends
`aq.research.round_started` for it, which starts one run of the policy. One
run is one round; the policy starts the next with `research.round.start`, or
ends the loop with `research.loop.stop`. One loop runs per project at a time.

Each `research.batch.start` answers with one handle for the whole batch; the
driver finishes batches on every pass and answers the join once, `finished`
or `timed_out`. Where a research command takes a task (`items_from`,
`review_task`), it also takes the `batch` a join returned for one of the
loop's batches: that batch's finished run tasks, in item order (all of their
items; for `review_task`, the first). An unscored stage, such as a plan or a
review, reports no task id of its own, so this is how a policy names its
output. A loop of another project than the policy's is refused
`loop_not_found`.
