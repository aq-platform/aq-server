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
