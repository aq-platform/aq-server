# Roles and profiles: operator's guide

This replaces the profile catalog administration that this file used to
describe. [Spec 0014](../specs/0014-roles-and-profiles.md) removed the catalog,
its activation routes (`/api/profiles/*`), modules, per-project agents and the
context qualification. The file keeps its name so existing links still work.

## The three documents

A task's agent is described by three independent choices. Each is one Markdown
document; the grammar is in the
[`aq-profiles` README](../../crates/aq-profiles/README.md).

| Document | Says | Chosen by |
| --- | --- | --- |
| Role (`developer`, `reviewer`) | The prompt (`## Role`, `## Rules`), the AQ operations the agent may use, and the execution profile it runs under. | The task. A task that names none gets its project's `default_role`. |
| Intelligence profile (`simple-low` … `deep-high`) | An ordered list of candidates: provider, model, reasoning effort, harnesses. Its id is the class the router assigns, and its `description` is what the router reads. | The router. A task that was not routed uses its project's `default_intelligence`. |
| Execution profile (`sandbox`) | Harnesses, sandbox environment, confinement, credential profile per harness, limits. | The role. |

None of them names a project, a repository or a node. Adding a project adds
nothing here.

## Editing

The documents are Settings documents, stored by the server. Edit them on the
Settings pages or through the owner API (human listener, owner role; writes
need `X-AQ-Request: 1`):

| Path under `/api/settings` | GET | PUT | DELETE |
| --- | --- | --- | --- |
| `/roles`, `/intelligence-profiles`, `/execution-profiles` | every document of that kind | | |
| `/<one of those>/{id}` | one document: `markdown`, parsed `fields`, `revision` | create or replace | delete |
| `/selection-defaults` | the selection policy every intelligence profile starts from | replace | |
| `/profiles/limits` | document sizes, snapshots, save receipts and offer refusals kept | replace | |
| `/profiles/snapshot` | the active snapshot digest and the store revision | | |
| `/routing-document` | the routing document: `markdown`, `revision` | replace | |
| `/model-suggestions` | models discovered per harness (suggestions only) | | |

- A PUT sends `{"markdown": "...", "expected_revision": "<n>", "operation_id": "<uuid>"}`.
  `expected_revision` is the revision last read (`"0"` for a new document).
  Repeating a request with the same `operation_id` returns the first answer.
- Every save validates all documents together. A valid save activates a new
  immutable snapshot, identified by its content digest, in the same
  transaction. An invalid save changes nothing and returns every problem.
- A document that something else names (a role's execution profile, a
  project's default role or level) cannot be deleted while it is named.

## Defaults

The server installs its shipped documents (`crates/aq-profiles/defaults`) at
start. Each is installed once: a default the owner deletes does not come back
at the next start, and a default added by a later release is installed at the
first start of that release. An edited default is never overwritten.

## Snapshots and what an attempt ran with

An attempt launches from the snapshot that was active when it was offered and
stays pinned to it. Two things are kept, both bounded:

- A summary on every attempt (`ran_with`: role, level, provider, model,
  reasoning, harness, execution profile, snapshot digest). It lasts as long as
  the attempt's record.
- The full text of each snapshot, once per digest, as a rolling set: the
  active snapshot, snapshots that live attempts are pinned to, and the most
  recent N others (`snapshots_kept` in `/profiles/limits`, default 20).
  Storage never refuses a save or a launch.

An attempt is live while it holds its task. The pins of attempts that no
longer do (settled, cancelled, abandoned, lost and released, never granted)
are released when the next attempt is created and before every activation
rolls, so a finished attempt never keeps a snapshot.

## A task that gets no offer

The task's work read lists why under `readiness.reasons`:

- `role_disabled`, `role_missing`, `level_missing`: a document the task needs
  is disabled or does not exist.
- `startup_over_limit`: the startup text (platform text, role, project notes,
  task, task thread, reporting contract) is larger than the limit. The reason
  gives both numbers, says whether the limit is the execution profile's
  `startup_context_bytes` or the startup ceiling Setting, and lists the bytes
  of every source (`sources`), so it shows what to cut. An owner's retry of
  the task overrides the refusal (the text is then bounded only by the 1 MiB a
  renderer delivers) and records who and why (`task_startup_overrides`).
- `platform_text_missing`: the server has no platform text for the execution
  profile's environment. Platform text ships with the server
  (`crates/aq-profiles/defaults/platform`); an environment without its own
  file gets `default.md`.
- `slot_resources_short`: the assembled offer needs more cpu, memory or disk
  than one slot of the polling node provides. The reason names the node and
  each short resource with both values; it stays until an offer of the task is
  published.

The last two are recorded by the offer path, one row per task, and removed
when a later offer of the task composes, so they clear at the next worker
poll after the cause is fixed. The newest `refusals_kept` tasks are kept
(`/profiles/limits`, default 1000).

### The startup text limits

`/profiles/limits` holds a `startup` group (defaults in brackets):

- `ceiling_bytes` [262144]: the most startup text of an attempt, 4096 to
  1,048,576. It replaces the project binding's `context_bytes` and the
  qualified harness's `limits.context_bytes` as the bound of the startup
  text, so raising it needs no new qualification. The execution profile's
  `startup_context_bytes` still applies when it is lower, and the shipped
  `sandbox` profile asks for 262144 (a profile already installed keeps its
  own value).
- `thread_bytes` [8192] and `thread_comments` [20]: the task thread (the
  newest comments, the questions and the unread mail) enters the startup text
  newest first within this many bytes and rows. Older entries are counted
  ("left out to fit the startup budget: 16 comments") and left to
  `aq comment list`. Each merge-queue return adds a failed-check comment, so
  this bounds what a bouncing task adds to its text.

There is no rollback route: to go back, save the earlier text again.

## Models

Any model an intelligence profile names may be offered on a harness a worker
has installed. There is no list of qualified models and no measurement. A
candidate that cannot launch fails its attempt with the harness's own error,
and the profile's fallback applies. `GET /api/settings/model-suggestions`
lists models that discovery has seen per harness; they are suggestions for the
editor and never a gate.

## Binding a project

A project takes work when both its binding and its effective execution entry
are enabled. The execution entry can come from the vault or, with
`research_loops`, from `project.execution.set`. For a project with a binding
record from repository onboarding or the development seed, use:

```sh
scripts/bind-project.py PROJECT_ID                 # show what would change
scripts/bind-project.py PROJECT_ID --apply
scripts/bind-project.py PROJECT_ID --default-role reviewer --default-intelligence complex-high --apply
scripts/bind-project.py PROJECT_ID --pin COMMIT --apply      # or --branch refs/heads/main
```

It checks that the role and level exist, saves the binding (enabled,
`default_role`, `default_intelligence`, ceilings that hold the role's
operations for this project and repository, the execution profile's
environment), and, when the config has no entry for the project or the source
changes, retains the starting commit in central aq-git and prints the entry to
add. A binding names no catalog and lists no allowed profiles; a binding that
still sends those fields is refused.

To configure the entry in the vault, use:

```toml
[[profiled_execution.projects]]
project_id = "…"
enabled = true
priority = 0
source = {kind = "immutable", object = {format = "sha1", hex = "…"}}
retention_handle = "…"
```

Add it, raise `[profiled_execution] revision` by one and restart the server.
`scripts/ms1-repin-project.py` moves an existing pinned entry of an aq-ms1
stack to the repository's current main. This changes the vault entry. A stored
entry for the project has precedence.

### Changing execution policy while the server is running

In builds with `research_loops`, an owner or the global supervisor can run
`aq run project.execution.set --params-file project-execution.json` for a
bound project. The params file contains the JSON fields `project_id`,
`enabled`, `priority`, `source`, `retention_handle`, and optionally
`placement` and `agent_grants`. Send the full entry on each call. Omitted
optional fields use their defaults.

The stored entry takes effect immediately. Set `enabled` to `false` to disable
execution even if the vault entry is enabled. The manual launch picker and
new manual launches also use the effective entry. The vault still supplies
runtime qualifications. Enabled entries require terminal protection.
`profiled_projects` in the `global.store_limits` Settings value defaults to
128 and accepts values from 1 through 128. Read and write that value with
`settings.get` and `settings.set`. Each project counts once across both
sources, including disabled entries. A lower limit restricts new entries
and future vault revisions.

The vault configuration digest identifies the installed revision during startup
and admission. It covers the revision, runtime qualifications, vault project
entries, and definition references. Vault-backed policy artifacts keep that
same digest and revision. A stored entry has its own digest and revision, so
adding or editing it leaves other projects' existing policy artifacts valid.
Retrying the same entry preserves its revision.

Per-project instructions go in the binding's `role_notes` (Markdown per role
id, added after the role's prompt), not in a role.

## Removed configuration

The context qualification list of `[profiled_execution]` and the `models` list
of each `[intelligence] qualified_harnesses` entry no longer exist. A config
that still has either fails to load with a message naming the key.

## Upgrading a store that had a profile catalog

Migration 0134 is not reversible; take a database backup first and run it with
no task running.

- The catalog, its environment pins, the context measurements and the
  Intelligence structure tables are dropped. Only the routing document's text
  is carried, as the first saved routing document.
- Every project binding loses `catalog_digest` and the three `allowed_*`
  lists and gets `default_role: developer` and
  `default_intelligence: standard-high`. Ceilings, nodes, groups,
  environments, repository and graph references and publication are kept. Set
  the real defaults afterwards with `scripts/bind-project.py`.
- Attempts from before keep their history. Each gets a `ran_with` summary
  from its launch record (the old agent, intelligence and execution profile
  ids without their version) with `snapshot_digest: null`.
- A supervisor keeps its control: `enabled` is not changed, and its stored
  choice becomes a level id plus the chosen candidate (provider, model,
  reasoning, harness). The old profile id is the level id; `fast-low` becomes
  `simple-low` and `fast-high` becomes `simple-high`; any other id is kept. A
  stored choice names no snapshot: it is resolved against the active snapshot
  each time the control is read or the supervisor starts. When the level does
  not exist or does not list that candidate, the supervisor stays enabled,
  does not start, and `GET /api/supervisors` shows `unavailable_reason` on its
  entry (the service's `stage` says the same), for example
  ``its level `standard-medium` no longer lists gpt-6.1-sol on codex; choose a
  level``. It starts by itself once the level lists the candidate again.
- An internal-work setting that names an old profile id is reported as
  missing and runs on the default.
