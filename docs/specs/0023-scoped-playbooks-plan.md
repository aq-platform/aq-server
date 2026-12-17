# 0023 plan: scoped playbooks

Date: 2026-12-12. Implements [0023](0023-scoped-playbooks.md), approved by the
owner on 2026-12-12. Work is done as AQ tickets in aq-playbooks, aq-server and
aq-dashboard, label `scoped-playbooks`.

## How this plan gets parallel work

AQ cannot make a task wait on a task in another project (the server refuses a
blocker outside the dependent task's project). So the plan avoids cross-project
gates instead of managing them:

- **Contracts are fixed here**, below. The dashboard builds every ticket against
  its mocks from these shapes, and the server builds to the same shapes. Neither
  waits for the other.
- **The engine work is three independent tickets** in different modules.
- **Only one hand-released gate exists before the final milestone**: the server
  vendoring the engine once the three engine tickets have merged (S0).
- Everything is behind the compile-time flag `scoped_playbooks` (a cargo feature
  in aq-server; in aq-dashboard, the same build-time mechanism other epic flags
  use), so every ticket merges to main on its own.

## Global constraints

- Flag `scoped_playbooks`, off by default, compile time, never a Setting.
- Migrations only add. With the flag off the server behaves exactly as today.
- No constraints on what a playbook may express: no kinds, no permitted-command
  lists, no rules about which playbook may call which.
- Every limit is a Setting.
- No new integration test binary in aq-server; no timing-sensitive tests.
- New library code in aq-server lives in `aq-playbook-authoring` or a new crate
  that does not depend on the `aq-server` crate.
- The inspector is complete: every field of a compiled step is rendered.

## Contracts

### Engine (aq-playbooks)

- An event's scope and an activation's scope may be `project:<uuid>`. The legacy
  value `project` stays valid. Matching stays "equal strings".
- `aq_playbooks_model::explain::step_reference(kind) -> &'static str`: the
  Markdown of `docs/steps/<kind>.md`, for invoke, decide, wait, call, join,
  for_each, return. Exhaustive over the step kinds.
- `aq_playbooks_model::explain::describe(artifact, dependencies) -> GraphDetail`,
  a pure function, serialised as the JSON under "Graph" below.

### Settings

| Key | Value | Default |
| --- | --- | --- |
| `global.playbooks.delivery`, `global.playbooks.routing` | playbook ID | the installed `delivery`, `routing` |
| `project.<id>.playbooks.delivery`, `project.<id>.playbooks.routing` | playbook ID or empty (use the default) | empty |
| `project.<id>.delivery.required_checks` | unset, or a list of check names (may be empty) | unset |
| `project.<id>.delivery.renumber_migrations` | true or false | false |
| `global.playbooks.supervisor_fix_attempts` | whole number | 3 |
| `global.playbooks.max_run_depth` | whole number | 3 |

### Commands

- `playbook.run.start`: also granted to a task's agent, project forced to the
  agent's own. The run records `started_by_task`.
- `playbook.run.wait {run_id, timeout_ms}` -> `{status, outcome, output}`;
  `status` is `running` when the time limit passes first.
- `playbook.run.show {run_id}`: granted to task agents for runs of their project.

### HTTP, under `/api/playbooks/library` (flag on)

```
GET    /                      ?project_id=        -> {items: [Node]}
POST   /                      {name, scope, purpose} -> Node
GET    /{id}                                      -> Playbook
DELETE /{id}                  ?expected_revision= -> 204
                              409 {code:"playbook_assigned", assigned:[{project_id|null, role}]}
GET    /{id}/description                          -> {markdown, revision}
PUT    /{id}/description      {markdown, expected_revision} -> {revision}
POST   /{id}/compiles         {expected_revision} -> {compile_id}
GET    /{id}/compiles                             -> {items: [Compile]}   newest first
GET    /{id}/compiles/{cid}/description           -> {markdown}
POST   /{id}/compiles/{cid}/answer   {answer: "keep" | "intended"}
POST   /{id}/compiles/{cid}/restore
GET    /{id}/graph            ?compile=           -> Graph
```

```
Scope    = {kind:"server"} | {kind:"project", project_id}
Node     = {id, name, scope, purpose, parent_id|null, revision,
            status: "never_compiled"|"compiled"|"compiling"|"edited"|"needs_answer"|"failed",
            differing_cases: number, active_artifact|null}
Playbook = Node + {calls:[command], reacts_to:[event],
            entries:{<name>:{manual:bool, takes:Shape, ends_with:{<outcome>:Shape}}},
            called_by:[{playbook_id, playbook_name, step_id}]}
Compile  = {id, status:"running"|"saved"|"needs_answer"|"refused"|"unable"|"failed",
            created_at_ms, finished_at_ms|null, by:{kind:"owner"|"supervisor"|"agent", name},
            artifact|null, active:bool, abilities_changed:bool, message|null,
            differences:[Difference]}
Difference = {case, situation, playbook_id, step_id,
            what:"call_input"|"outcome"|"missing_call"|"extra_call",
            field|null, expected, actual}
```

A child has `parent_id` set, no description of its own and no compiles of its
own; its graph is read by its own ID.

### Graph

```
Graph  = {artifact, entries, steps:[Step], values:[Value], chains:[Chain]}
Step   = {id, kind, title, raw,                       // raw = the exact compiled step
          exits:[{label, when, to|null, ends_run:bool}],
          error_exit: {to}|null,
          source: {line, text}|null,
          reference: {summary_markdown, url},
          detail}                                     // by kind, below
Value  = {name, written_by:[step_id], read_by:[{step_id, path}], shape:Shape}
Chain  = {label, member, steps:[step_id]}             // joins on one member, linked by no_match
Formula= {text, refs:[{name, written_by:step_id|null}], names:[{id, name}]}
Field  = {name, formula:Formula, required:Shape|null}

detail by kind
  invoke   {command, input:[Field], bind|null, answers:[outcome]}
  decide   {condition:Formula}
  wait     {event, correlation:Formula|null, deadline_ms|null, bind|null}
  call     {playbook_id, playbook_name, entry, mode, input:[Field],
            outcomes:[{name, returns:Shape, exit|null}], bind|null}
  join     {members:[{key, value, written_by, command|null, playbook_id|null}],
            mode, accepted_outcomes, deadline_ms|null, remaining, bind|null}
  for_each {items:Formula, body:[step_id], bind|null}
  return   {outcome, output:Formula}
```

`refs[].written_by` is null when the name comes from the run's input.
`names` gives a display name for a known ID inside the formula (a project).
The graph response carries no description Markdown.

## Tickets

State is the state at filing. "After" lists blockers in the same project, set as
AQ dependencies. A cross-project gate is written in words and released by hand.

### aq-playbooks (all start at once)

| # | Ticket | After |
| --- | --- | --- |
| E1 | Scope may name a project: `project:<uuid>` accepted for events and activations in contracts, compiler, runner, Postgres adapter and CLI; legacy `project` unchanged | - |
| E2 | Step reference pages `docs/steps/<kind>.md`, `explain::step_reference`, and a Pages workflow that builds the site (Pages itself is switched on by the owner) | - |
| E3 | `explain::describe`: the Graph contract as a pure function of an artifact, with a completeness test per step kind (every field of the compiled step appears in the detail) | - |

### aq-server

| # | Ticket | State | After |
| --- | --- | --- | --- |
| S1 | Library records: scope and name on every playbook, Markdown on the record, save without compile, add, delete with the assigned refusal, the additive migration, and the library list, playbook, description and compile-start routes | active | - |
| S2 | Compile feedback: per-case differences stored and returned, the keep and intended answers, the previous artifact given to the authoring agent, compile history, description at a compile, restore | active | - |
| S3 | Assignment and project facts: the Settings keys, validation, the migration filling the seven projects, and the facts given to a playbook for the event's project | active | - |
| S4 | The home project goes: run start, inspection reads, the integration binding lookup, credential profiles and grants use the event's or caller's project | active | - |
| S5 | Library reads for the tree: `calls`, `reacts_to`, `entries`, `called_by`, child nodes and status; graph kept per artifact digest; description removed from the graph response | active | S1 |
| S6 | Supervisors: notified when a compile does not save, authoring rights for playbooks they own, the fix-attempts limit, who made each compile | active | S1, S2 |
| S7 | Agents run playbooks: the grants, `playbook.run.wait`, `started_by_task`, the depth limit | active | S4 |
| S0 | Vendor aq-playbooks with E1, E2 and E3 | draft, released by hand when the three have merged | - |
| S8 | Scoped activations: events carry `project:<id>`, one activation per project and role rewritten on assignment, default, project and compile changes; a result in flight stays on its playbook | active | S0, S1, S3, S4 |
| S9 | Graph route returns `explain::describe` and the step references | active | S0, S5 |
| S10 | Installed defaults: `delivery` and `routing` shipped with their compiled artifacts and seeded on a new installation; the delivery description rewritten to read project facts, with no project table | active | S3, S8 |

### aq-dashboard (all against mocks built from the contracts)

| # | Ticket | State | After |
| --- | --- | --- | --- |
| D1 | Now, no flag: on 409 reload the list and repeat the selection; show an error only if that fails | active | - |
| D2 | Library tree and shell: the tree with scope groups and status, selection by playbook ID in the URL, the four tabs, the Workflow tab reading the Graph contract, the header (Calls, Reacts to, Takes, Ends with, Called by) | active | - |
| D3 | Step inspector: nothing collapsed, a renderer per step kind covering every field, formulas with links, ways out, values table, chain outline, document line, reference excerpt and link, the compiled step | active | - |
| D4 | Settings: the two dropdowns with the "does not react" note, required checks and renumber fields, the link to the tab; the routing editor removed | active | - |
| D5 | Description tab: read, edit, save, the compile prompt; Add playbook; Delete with the assigned message | active | D2 |
| D6 | Compile tab (outcome, differences, the two answers, compile again) and Versions tab (list, view, restore); "Other versions" removed | active | D2 |
| D7 | Following calls: double-click and "Open called playbook", the trail, Back, Called by | active | D2, D3 |

### Milestone

| # | Ticket | State |
| --- | --- | --- |
| M1 | Operator, on the host: build the server and dashboard with the flag on, deploy, check each project's assignment and facts, and watch one real result delivered through a project-scoped activation. Record the run ID and screenshots of the tree, a call step and the Settings dropdowns | draft, released by hand when every ticket above has merged |

Removing the flag, the two `global.documents.*` keys and the built-in records is
a later ticket, filed when the owner confirms the epic.

## What runs at once

At filing: E1, E2, E3, S1, S2, S3, S4, D1, D2, D3, D4 (eleven). Then S5, S6, S7,
D5, D6, D7 as their in-project blockers merge. S8, S9 and S10 wait on S0.

## Review focus

Cases the spec implies that a ticket's own tests could miss. Each is written
into the acceptance criteria of the ticket named.

1. A project added after the default was set gets activations without anyone
   touching Settings (S8).
2. Changing a project's assignment while one of its results is mid-delivery:
   the run finishes on the old playbook and the next result uses the new one (S8).
3. Deleting a playbook that only the server default points at is refused and the
   message names the default (S1).
4. A compile that needs an answer leaves the active artifact and every
   activation untouched (S2, S8).
5. `required_checks` unset holds with "delivery is not configured"; an empty
   list merges without waiting (S3, S10).
