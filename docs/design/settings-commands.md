# Settings commands: `settings.list`, `settings.get`, `settings.set`

Status: design, for review by the owner. Task b2d5f8a1, under epic a1c4e7f0
(owner request, 2026-12-05). The implementation increments are in
[settings-commands-impl-plan.md](settings-commands-impl-plan.md). Nothing here
is implemented yet.

## 1. What the owner asked for

Supervisors must be able to read and update every setting in AQ through three
commands: `settings.list`, `settings.get` and `settings.set`. These replace the
per-group commands (`settings.<group>.show/set`, `internal.settings.*`,
`routing.*`, `performance.delivery.*`, `supervisor.set`, `project.set` for
binding edits) and fill the gaps where a setting has no command at all.

Scope model (owner):

- The owner and the global supervisor list, get and set global settings and
  any project's settings.
- A project supervisor lists and gets its own project's settings, and sets
  only the subset that is safe to delegate. It cannot read or set global,
  platform or credential settings.
- Credentials and secrets are never readable.

The most urgent gap is that an intelligence level (profile) cannot be edited by
command. The owner is blocked on changing a level's model (sol 6.1 to 6.2).
The HTTP route `PUT /api/settings/intelligence-profiles/{id}` exists, but no
registry command reaches it. The implementation plan therefore puts level
editing in its first increment.

## 2. What is wrong today

1. **Sprawl.** There are 24 `settings.<group>.show/set` commands, one pair per
   role-store value. Beside them are `internal.settings.show/set/operation.show`,
   `routing.show/set/document.show`, `performance.delivery.show/set`,
   `supervisor.set`, `session.manual.slots.set` and `project.set`. They differ
   in parameter names, in how the revision is typed (string or integer) and in
   whether they take an operation ID.
2. **Settings with no command.** Role, intelligence-level and
   execution-profile documents; swarm settings; provider settings; worker
   management (labels, `max_agents`, the default node slots); environment limits;
   notification routes; the owner availability switch (an action only).
3. **Uneven fences.** `routing.set` takes neither `expected_revision` nor
   `operation_id` and records no actor. The playbook source writes take no
   operation ID.
4. **Scope is a by-product of transport, not a rule.**
   - **Owner bridge** (`aq-supervisor-control/src/owner.rs`). It gives the
     global supervisor every owner command. A project supervisor gets
     through only when the path names its own project. Every `/api/settings/*`
     path names no project, so a project supervisor can read **no** setting by
     command, not even its own project's delivery-reporting preference.
   - **Admin nest** (`/v1/supervisor/admin`, `aq-supervisor-control/src/admin.rs`).
     Behind the `settings` scope it forwards these paths to owner handlers:
     routing, the routing document, the intelligence-level documents
     (including PUT and DELETE), internal work, the source-retention limits and
     the playbook sources. Its own comment says "A project supervisor is not
     narrowed". So a project supervisor can write those global settings over
     raw HTTP, though no command describes that.
   - **Self-escalation.** The global supervisor can set
     `supervisor_limits.server_restart_enabled` and `server_deploy_enabled`
     itself through `settings.supervisor_limits.set`. The `server.restart` and
     `server.deploy` summaries call those flags an owner opt-in.
5. **Who changed what is lost.**
   - **Stored as the owner.** A supervisor's settings write is stored under
     its approving owner. This holds for `role_settings_operations.actor_id`,
     `project_execution_binding_history.actor_id` and
     `supervisor_controls.approved_by`.
   - **The only trace of the supervisor** is the `command_audit` row. That row
     records the decision before the call runs, not its outcome. It is best
     effort and has no value and no reason. The `reason` a caller sends is
     dropped, because the `settings.*` params schemas do not accept it.
   - **Raw HTTP leaves nothing.** A raw HTTP call to the bridge leaves no
     supervisor trace at all.
6. **`aq_describe` special-cases the names.** `describe_settings`
   (`aq-supervisor-host/src/tool.rs`) works by rewriting `.set` to `.show`. Its
   test assumes at least 24 `settings.*` commands.

## 3. Inventory

Every configurable value in AQ, where it is stored, how it is revised, what
reads and writes it today, and the key it gets (§5). Paths below are relative to
`crates/`. "Bridge" means the owner bridge `/v1/supervisor/owner`, through which
the global supervisor reaches every owner route. "Admin nest" means
`/v1/supervisor/admin`. "G" is the global supervisor and "P" a project
supervisor.

### 3.1 Role store (`aq-role-settings`, table `role_settings` + `role_documents`)

**Revision model.** The store has one revision, `role_settings.revision`,
which every change increments. Each value records the store revision at which it
last changed, and that number is its revision. A document's revision is the
store revision at its last save; creating a document expects 0. Every change
validates the whole document set and activates a new snapshot in the same
transaction (spec 0014 §7).

**Idempotency.** `role_settings_operations` (operation ID, actor, request
digest, receipt) keeps the most recent `operations_kept` receipts; a repeat
beyond them is a new request.

Every row below is served by an owner HTTP route under `/api/settings/`, which
G can reach through the bridge. No P can reach any of these routes by command.

| Setting | Stored in | Command today | Key (§5) |
|---|---|---|---|
| Intelligence levels (profiles): candidates table, optional `## Selection` | `role_documents` kind `intelligence` | `intelligence.list` (read all). **No write command**; PUT/DELETE `/api/settings/intelligence-profiles/{id}` (also through the admin nest) | `global.intelligence.profiles.<id>` |
| Roles | `role_documents` kind `role` | **none** (PUT/DELETE `/api/settings/roles/{id}`) | `global.roles.<id>` |
| Execution profiles (harnesses, environment, confinement, credential profile names, limits) | `role_documents` kind `execution` | **none** (PUT/DELETE `/api/settings/execution-profiles/{id}`) | `global.execution.profiles.<id>` |
| Selection defaults (attempts, fallback, cost, wake, launch backoff and deadline) | `role_settings.selection_defaults` | `settings.selection_defaults.show/set` (partial merge) | `global.selection_defaults` |
| Store limits (document sizes, snapshots and operations kept, refusals kept, playbook driver, startup text, graph) | `role_settings.limits` | `settings.profiles.limits.show/set` | `global.store_limits` |
| Active snapshot digest | `role_settings.active_digest` | GET `/api/settings/profiles/snapshot` (no command) | `global.profiles_snapshot` (read-only) |
| Additions to the project supervisor role text | `role_settings.supervisor_markdown` | `settings.supervisor_document.show/set` | `global.documents.project_supervisor` |
| Additions to the global supervisor role text | `role_settings.global_supervisor_markdown` | `settings.global_supervisor_document.show/set` | `global.documents.global_supervisor` |
| Observation limits | `role_settings.observation_limits` | `settings.observation_limits.show/set` | `global.observation_limits` |
| Node limits (sandbox headroom, build-cache keys, deferral attention) | `role_settings.node_limits` | `settings.node_limits.show/set` | `global.node_limits` |
| Authoring limits | `role_settings.authoring_limits` | `settings.authoring_limits.show/set` | `global.authoring_limits` |
| Source-retention byte limits | `role_settings.source_retention_limits` | `settings.source_retention_limits.show/set` | `global.source_retention_limits` |
| Delivery limits | `role_settings.delivery_limits` | `settings.delivery_limits.show/set` (partial merge) | `global.delivery_limits` |
| Supervisor limits (digest, mail, inspect, diagnostics, credential TTL, GitHub profile, server-control flags and timeouts) | `role_settings.supervisor_limits` | `settings.supervisor_limits.show/set` (partial merge) | `global.supervisor_limits` |
| Environment limits (feature `project_environments`) | `role_settings.environment_limits` | **none**, no HTTP route either | `global.environment_limits` |

### 3.2 Other global stores

| Setting | Stored in | Revision / idempotency | Read / write today | Key |
|---|---|---|---|---|
| Internal work: default profile and per-purpose overrides (5 purposes) | `internal_work_settings` (singleton, `revision`, `document`) | String `expected_revision`. `internal_work_settings_operations` replays per actor | `internal.settings.show/set/operation.show`. G through the bridge; P through the admin nest | `global.internal_work` |
| Routing switch (`enabled`) | `routing_state.enabled` | **none**: no fence, no operation ID, no actor | `routing.show/set`. G through the bridge; P through the admin nest | `global.routing` |
| Playbook sources (binding, purpose, markdown, commands, events) | `playbook_sources` (`revision`), `playbook_authoring_runs`, `playbook_source_grants` | Only `edit` takes `expected_revision`; no operation IDs | `playbook.source.list/show/register/edit/author/rollback/remove`. G through the bridge; P through the admin nest (P is refused `playbook.*` on the bridge only) | `global.playbooks.sources.<id>` (document and in-effect status only, §5.5) |
| Swarm: mode, normal/reduced level matrices, supervisor capacity, provider and cell limits, balancing | `swarm_settings` (singleton) | String store revision. `swarm_setting_operations` | **none** (`/api/settings/swarm[/limits\|/mode]`); `dashboard.swarm` reads | `global.swarm` |
| Providers: member providers, `codex_login_max_age_days` | `provider_settings` (singleton) | Store revision **and** `expected_available_revision` (digest of the configured providers). `provider_settings_operations` | **none** (`/api/settings/providers`) | `global.providers` |
| Worker management: per machine or node `label`, `max_agents`, `removed` | `worker_settings` (per row) | Integer revision per row. `worker_setting_operations` | **none** (`/api/worker-management/{kind}/{id}`) | `global.workers.machines.<key>`, `global.workers.nodes.<id>` |
| Default slots for new nodes | `node_slot_default` (singleton) | Revision, compare-and-swap. Shares `worker_setting_operations` | **none** (same route, `default/node-slots`) | `global.workers.default_slots` |
| Owner availability switch | `owner_availability` (singleton, generation) | Generation plus operation ID | action `swarm.availability.set` | `global.availability` |
| Notification routes (recipient, endpoint key, enabled, retry policy, project or workspace scope) | `notification_routes` (≤128) | `expected_revision + 1`. `notification_operations` | **none** in the catalog; `aq-notify route` CLI; owner role only | `global.notifications.routes.<route_id>` |
| Supervisors: enabled, intelligence level and candidate | `supervisor_controls` (per conversation; `approved_by`) | Integer revision. `supervisor_control_operations` keyed by operation ID | `supervisor.list`, `supervisor.set` | `global.supervisors.<conversation_id>`, and `project.<id>.supervisor` for a project supervisor |
| Credentials registry: credential profiles, versions, `needs_reload` | `intelligence_registry`, `intelligence_credential_definitions`, `credential_material_revisions` (digests only), `credential_login_states` | Config revision; material versions | `intelligence.registry.show`, `provider.accounts`; `provider.credential.reload`, `.report_rejection` | `global.credentials.<profile>`: **presence only** (§6.4) |

### 3.3 Project settings

| Setting | Stored in | Revision / idempotency | Read / write today | Key |
|---|---|---|---|---|
| Project binding (fields in §5.4) | `project_execution_bindings` (+ `_history` with actor, `project_execution_operations`) | Integer `revision`, +1 per change. 0 creates. Operation ID replays | `project.show`, `project.revision.show`; `project.set` replaces the whole binding. P may read its own and is refused `project.set` | `project.<id>.binding` |
| Delivery-reporting preference: project default and per work class (`not_tracked`, `confirmed_completion`, `target_branch_merge`, `null` inherits) | `performance_delivery_definitions` (append-only history) | Integer revision per (project, work class). Operation ID unique | `performance.delivery.show/set`. G only; the path names no `projects` segment, so P is refused | `project.<id>.delivery_reporting`, `project.<id>.delivery_reporting.work_classes.<class>` |
| Hand-started session slots per worker | `manual_project_slots` (per node and project) | Integer revision per row. `manual_agent_operations` | `session.manual.list`, `session.manual.slots.set` (its schema says `maximum: 8`; the handler allows 1024) | `project.<id>.manual_slots.<node_id>` |
| Project supervisor control | `supervisor_controls` | as above | `supervisor.set` | `project.<id>.supervisor` |

### 3.4 Not settings (out of scope)

These stay where they are and get no key:

- **Controls.** These are actions with a reason and side effects, not
  configuration, so they keep their commands:
  - project: `project.pause`, `project.resume`, `project.disable`,
    `project.delete`
  - machines: `worker.start`, `worker.stop`, `worker.drain`
  - server: `server.restart`, `server.deploy`
  - supervisors: `supervisor.restart`
  - attempts: `attempt.cancel`
  - playbooks: `playbook.source.register/author/rollback/remove`,
    `playbook.activation.*`
  - credentials: `provider.credential.reload`
  - tasks: `task.retry` limit overrides (`task_limit_overrides`)
- **Runtime records.**
  - `manual_agent_slots`, `execution_attempt_slots`
  - `playbook_engine_bindings` (the server's own record of the active artifact)
  - `accounting_policy_events`, `notification_budget`,
    `notification_policy_events`
  - `terminal_control_acl`: a per-terminal grant with an expiry, not a
    setting
- **Startup configuration.** `<vault>/config.toml` holds server, auth,
  enrollment, workers, intelligence credentials, playbook deployments,
  notification destinations, host control, source retention, provider quota,
  onboarding credential profiles and the rest. Environment variables such as
  `DATABASE_URL` and `AQ_DEPLOYMENT` are startup configuration too. All of it
  is read once at start and changes only with a restart. It holds secret file
  paths and credentials. Exposing it is a separate question (§10, Q5).
- **Compiled text and constants.**
  - The platform prompt (`aq-profiles/defaults/platform/*.md`)
  - The notification flood window and retention
- **Retired.** `routing_policies` (dropped in 0121) and
  `profile_catalog_registry` (dropped in 0134).

## 4. Goals and non-goals

Goals:

- **One command set.** Three commands cover every setting in §3.1–§3.3. Every
  setting is addressed by one stable key.
- **One write contract.** Every write uses the same rules:
  - an `expected_revision` fence
  - an `operation_id` that makes a retry safe
  - validation errors that name each failing key and field
- **One scope rule.** The rule is decided per key class (§6) and applied
  identically to the owner, the global supervisor and project supervisors,
  whatever the transport.
- **Real authorship.** A journal records who really made each change
  (supervisor or owner), with the reason.

Not goals:

- Changing what any setting means, its validation, or its storage.
- Changing the dashboard. Its REST routes stay; the dashboard keeps using them.
- Agents (task sessions). They get no settings command.
- Startup configuration and secrets editing.

## 5. Keys

### 5.1 Grammar

A key is a dot-separated path: `root.segment.segment…`.

- **Root.** The root is `global` or `project.<project_id>`. The project ID is
  a UUID.
- **Segments.** A segment is `[a-z0-9][a-z0-9_-]{0,127}`; document IDs and
  enum-like map keys use the same alphabet. A value that does not fit, such as
  a provider name with a dot, is percent-encoded. The key catalog says which
  segments are IDs.
- **Lists.** A list of records keyed by a natural key is addressed by that
  key. Examples are swarm provider limits (by provider) and cell limits (by
  provider and level):
  `global.swarm.limits.cell_limits.<provider>.<level>`.

### 5.2 Units and fields

- **Unit.** A unit is the smallest thing with its own revision. Examples are
  `global.node_limits`, `global.intelligence.profiles.standard-high` and
  `project.<id>.binding`.
- **Field.** Any key below a unit is a field of that unit, for example
  `global.supervisor_limits.digest_interval_ms` or
  `project.<id>.binding.default_intelligence`.
- **Collection.** A collection is a key whose members are units created and
  deleted by ID, for example `global.intelligence.profiles`.

Every key resolves to exactly one unit, or is a collection. A field has the
revision of its unit.

### 5.3 Global keys

The delivery and routing texts are not settings (spec 0023). A write to
`global.documents.delivery` or `global.documents.routing` is refused with a
message that names `playbook.library.edit` and `playbook.library.compile`.

```text
global.intelligence.profiles.<id>        document (Markdown)
global.roles.<id>                        document (Markdown)
global.execution.profiles.<id>           document (Markdown)
global.selection_defaults                object; fields by name
global.store_limits                      object; fields by name
global.profiles_snapshot                 read-only: active digest and store revision
global.documents.{project_supervisor,global_supervisor}
                                         document (Markdown), appended to the shipped role text
global.{observation,node,authoring,source_retention,delivery,supervisor,environment}_limits
                                         object; fields by name
global.internal_work                     .default_profile_id, .overrides.<purpose>
global.routing                           .enabled
global.playbooks.sources.<id>            .markdown writable; the rest read-only
global.swarm                             .active_mode, .normal, .reduced, .limits.*
global.providers                         .providers, .codex_login_max_age_days
global.workers.default_slots
global.workers.machines.<machine_key>    .label, .max_agents, .removed
global.workers.nodes.<node_id>           .label, .max_agents, .removed
global.availability                      .available
global.notifications.routes.<route_id>
global.supervisors.<conversation_id>     .enabled, .intelligence_profile
global.credentials.<profile>             presence only
```

### 5.4 Project keys

`project.<id>.binding` is one unit, with the revision of the binding row. Its
fields are listed below with their class (§6):

| Field | Class |
|---|---|
| `default_role`, `default_intelligence`, `role_notes.<role>`, `default_environment` (must be one of `allowed_environments`) | delegable |
| `name`, `allowed_node_ids`, `allow_enrolled_nodes`, `allowed_worker_groups`, `allowed_environments`, `policy`, `context`, `ceilings.*`, `publication.*` | project |
| `repository_id`, `repository_adapter_reference`, `graph_adapter_reference`, `graph_workspace_id` | project (owner question Q2) |
| `schema_version`, `project_id`, `repository_binding_generation`, `enabled` | read-only. `enabled` changes with `project.disable`. |

Further project keys:

| Key | Class |
|---|---|
| `project.<id>.delivery_reporting`, `.work_classes.<class>`: one unit each | delegable. The preference only selects what is reported and confers no scheduling or merge authority (operations/fleet-performance.md). |
| `project.<id>.manual_slots.<node_id>`: one unit each | project. Slots consume node capacity that other projects share. |
| `project.<id>.supervisor`: the project supervisor's control | project. A project supervisor reads its own control and cannot change its own model or switch itself on. |
| `project.<id>.state` (`paused` with reason and actor, `enabled`) | read-only. It changes through the controls in §3.4. |

### 5.5 Mapping to backends

Each unit maps to exactly one backend: the existing store function that owns
it. Some keys need care:

- **Playbook sources.** Only `markdown` maps to `playbook.source.edit`.
  `register`, `remove`, `author` and `rollback` stay playbook commands. Each
  of those starts or stops a lifecycle, and the `commands` and `events` lists
  define the playbook's grants.
- **Providers.** The unit has two fences. Its revision string is composite
  (§7.1).
- **Delivery reporting.** A `null` value restores inheritance, as
  `performance.delivery.set` does today.

## 6. Scope

### 6.1 Callers

- **Owner.** The admin listener with an owner session, or the CLI as the
  owner.
- **Global supervisor (G).** A supervisor principal whose conversation has no
  project.
- **Project supervisor (P).** A supervisor principal of project X. It is
  limited to `project.X.*`.
- **Agents and viewers.** They have no settings command. A viewer's
  `settings.list` and `settings.get` are a later question (Q6).

### 6.2 Key classes

Each key in the catalog has exactly one class:

| Class | Owner read / write | G read / write | P (own project) read / write | Examples |
|---|---|---|---|---|
| `delegable` | yes / yes | yes / yes | yes / yes | `project.X.binding.default_intelligence`, `.default_role`, `.role_notes.*`, `.default_environment`, `project.X.delivery_reporting*` |
| `project` | yes / yes | yes / yes | yes / no | other binding fields, `project.X.manual_slots.*`, `project.X.supervisor` |
| `global` | yes / yes | yes / yes | no / no | `global.intelligence.*`, `global.roles.*`, limits groups, swarm, workers, internal work, routing, playbook sources, notification routes |
| `owner_write` | yes / yes | yes / **no** | no / no | §6.3 |
| `secret` | presence only / via own flow | presence only / via own flow | no / no | `global.credentials.*` |
| `read_only` | yes / no | yes / no | as its unit's read | `global.profiles_snapshot`, `global.settings_journal`, binding `schema_version`, `project.X.state` |

Two consequences:

- **A field's class can differ from its unit's.** A write is allowed when
  every field it changes is writable for the caller. A field-level set
  changes exactly one field. A unit-level set changes the fields whose values
  differ from the stored ones, and each of those fields is checked.
- **Reading is per unit.** If P may read a unit, P may read every field in it.
  No field of a readable unit is a secret, because secrets have their own
  units.

### 6.3 `owner_write` keys

The global supervisor may read these keys but not write them. Each one would
let a supervisor widen its own authority, or speak for the owner:

- `global.supervisor_limits.server_restart_enabled`, `.server_deploy_enabled`,
  `.server_control_cooldown_ms`, `.server_control_health_timeout_ms`,
  `.server_control_timeout_ms`: the owner opts in to these and they guard
  `server.restart` and `server.deploy`.
- `global.supervisor_limits.github_profile`, `.github_projects_enabled`: these
  give supervisors a GitHub credential.
- `global.supervisor_limits.credential_ttl_ms`: the lifetime of the
  supervisor's own credential.
- `global.documents.global_supervisor`: the global supervisor's own role text.
- `global.supervisors.<global conversation>`: the global supervisor's own
  enable switch and model.
- `global.availability`: the owner's own availability.

This narrows the global supervisor compared with today, where it can set all of
these through the bridge (§2, item 4). The list is the owner's to confirm (Q1). Until
the owner answers, the implementation uses this list. The same rule applies to
the legacy routes when a supervisor calls them, so that the old path does not
stay open (impl plan, increment 2).

### 6.4 Secrets

Secret values never leave the server through these commands. Secret values are
login material, tokens, secret files, the notification destination secret
files and private fingerprints.

- **Presence only.** A `secret` key answers presence and state only: id,
  kind, configured version, registry revision, `needs_reload`, last
  validation time.
- **Writes are refused.** `settings.set` on a secret key is refused with
  `secret_setting`, which names the command that does handle it
  (`provider.credential.reload`).
- **References are not secrets.** References to credentials are ordinary
  values: an execution profile's credential profile name, a project's
  publication target, a GitHub profile name.
- **Two guarantees.** The catalog is built so that no non-secret unit
  contains secret bytes. A conformance test asserts that every value a
  `settings.get` can return round-trips through the existing redaction
  checks (impl plan, increment 6).

### 6.5 Where the rule is enforced

The rule is enforced once, in the settings service (§8.1), from the key
catalog. The command layer only authenticates the caller. The owner bridge and
the admin nest are not used for settings (§8.2). Once the new commands cover
what they serve, the admin nest's settings paths are narrowed for project
supervisors and then retired (impl plan, increments 3 and 7).

## 7. Commands

### 7.1 Common rules

- **Revision.** A revision is an opaque string. For every backend today it is
  the decimal integer the backend already uses. For `global.providers` it is
  `"<store revision>:<available revision>"`, so that a single
  `expected_revision` carries both fences. Callers echo it back and never do
  arithmetic on it. A unit that does not exist yet has revision `"0"`.
- **`operation_id`.** The operation ID is a UUID, at the top level of the
  `CommandRequest` as for other commands (the command surface copies it into
  params). Repeating a set with the same caller, operation ID and request
  returns the first receipt with `"replayed": true`. The same operation ID with
  a different request, or from another caller, is refused with
  `operation_conflict`.
- **`reason`.** An optional top-level reason, at most 1024 bytes, recorded in
  the journal (§8.3). The settings params schema accepts it, so it is no longer
  dropped.
- **Errors.** Errors are typed refusals (the agent-grants `Refusal` shape)
  with these codes:

| Code | HTTP | Body adds | When |
|---|---|---|---|
| `unknown_setting` | 404 | `key`, `nearest` (the longest known prefix, and up to 5 child keys) | No such key or ID |
| `setting_forbidden` | 403 | `key`, `class`, `needs` (`owner`, `global_supervisor`) | The class does not allow this caller |
| `secret_setting` | 403 | `key`, `use` (the command that handles it) | A read of a secret value, or a set of a secret key |
| `stale_revision` | 409 | `key`, `unit`, `current_revision` | `expected_revision` is not the unit's revision |
| `invalid_setting` | 400 | `problems: [{key, message}]` | The value fails validation. Each problem names the full key of the failing field (for example `global.supervisor_limits.inputs_per_hour`), or the document key plus the problem the document parser reports (for example `global.intelligence.profiles.standard-high: candidate 2: unknown harness`). All problems are returned, not only the first. |
| `operation_conflict` | 409 | `operation_id` | See above |
| `read_only_setting` | 403 | `key`, `use` when a control changes it | A set of a read-only key |

### 7.2 `settings.list` (read)

Params:

```json
{"prefix": "global.intelligence", "project_id": "…", "depth": "units", "after": "…", "limit": 100}
```

- `prefix`: default `""`. A key prefix that ends at a segment boundary.
- `project_id`: a shorthand for the prefix `project.<id>`.
- `depth`: `units` (the default) or `fields`. `fields` adds every field key of
  each unit with its type.
- `limit`: 1–200, default 100. `after` is the cursor from the previous page.

The answer has the keys the caller may read, in key order; it never mentions a
key the caller may not read. A project supervisor sees only `project.<own id>.*`.
Each entry looks like this:

```json
{"key": "global.intelligence.profiles.standard-high", "kind": "unit",
 "class": "global", "access": {"read": true, "write": true},
 "revision": "412", "type": "markdown_document",
 "summary": "Intelligence level: candidates and selection overrides",
 "schema": {"$ref": "…"}, "replaces": "intelligence.list"}
```

Field details:

- `kind` is `unit`, `field` or `collection`.
- `revision` appears on units only.
- `schema` is a JSON Schema for object values. Document values get a
  description of the Markdown grammar instead (a pointer to the grammar in
  `aq-profiles/README.md` for profile documents).
- `replaces` names the legacy command, while one exists.
- **Reference fields.** For a field that references other settings (for
  example `default_intelligence`), `schema.enum` lists the IDs the caller may
  choose, so that a project supervisor can choose a level without reading the
  global level documents (Q3).

### 7.3 `settings.get` (read)

Params: `{"key": "…"}`. The answer:

```json
{"key": "global.supervisor_limits.digest_interval_ms",
 "unit": "global.supervisor_limits", "revision": "377",
 "value": 600000, "default": 600000, "class": "global",
 "access": {"read": true, "write": true}}
```

- **Documents.** For a document, `value` is the Markdown and `parsed` holds
  the fields it parses to, or `problem`, as the Settings documents routes show
  today.
- **Inherited values.** `default` is the value used when the stored value is
  absent. For keys that inherit (delivery reporting), `effective` is the value
  in force and `inherited_from` is the key it comes from.
- **Secrets.** A secret key answers `{"key", "revision", "present": true,
  "state": {…}}` with no `value`.
- **Collections.** Get on a collection is refused with `unknown_setting`, and
  `nearest` lists its members. Collections are listed with `settings.list`.

### 7.4 `settings.set` (mutation)

`operation_id` and `reason` are top level; params:

```json
{"key": "global.intelligence.profiles.standard-high", "value": "---\nid: standard-high\n…",
 "expected_revision": "412"}
```

- **Unit key.** A set on a unit key replaces the value.
  - Groups that merge partially today (selection defaults, delivery limits,
    supervisor limits) keep merging. A field the request leaves out keeps its
    stored value.
  - Every other object unit requires the whole value.
- **Field key.** A set on a field key changes that field only. The server
  reads the unit, replaces the field and writes the whole unit, all at
  `expected_revision` and in one backend transaction. A caller never resends,
  and so never resets, fields it did not mean to touch.
- **Collection members.** A set with `expected_revision` `"0"` on a key that
  does not exist creates the member. A `null` value deletes the member, which
  the role store refuses while something references it, as today.
- **`null` elsewhere.** On keys that inherit, `null` restores inheritance. On
  any other key, `null` is refused unless the field's schema is nullable.

The answer:

```json
{"key": "…", "unit": "…", "previous_revision": "412", "revision": "413",
 "replayed": false, "digest": "sha256:…"}
```

`digest` is the active role snapshot for role-store keys, and absent for others.

### 7.5 Why three commands and not more

- **Operation receipts.** `settings.operation.show` is not needed. A receipt
  is recovered by repeating the set with the same operation ID, and the
  journal is readable through `settings.list` and `settings.get` on
  `global.settings_journal` (read-only, owner and G, bounded pages; Q4).
- **Delete.** There is no `settings.delete`: `null` covers deleting and
  inheriting.
- **CLI.** The CLI forms are `aq settings list`, `aq settings get <key>` and
  `aq settings set <key> --value-file …`.

## 8. How it is built

### 8.1 Settings service

The service is a new workspace crate, `aq-settings`. aq-server is over the
40,000-line lib target, so the logic does not go there. It holds:

- **Key catalog.** One table: key pattern, class, type and schema, backend,
  legacy command, and owner-write fields. It is built from the stores' own
  types, so a new field of a limits group gets a key without an edit here.
- **Key parser and the scope check** (§6).
- **Field merge** for field-level sets.
- **The `Backend` trait.** Per unit: `read`, `write(value, expected_revision,
  operation_id, actor)` and `list(prefix)`. Each store crate implements it next
  to its store: aq-role-settings, aq-internal-work, aq-swarm-settings,
  aq-manual-sessions, aq-supervisor-control, and the server modules for the
  project bindings, routing, notifications and performance preferences. The
  store's own validation, fence and operation table stay authoritative. The
  service passes them the same operation ID.
- **The journal** (§8.3).

### 8.2 Routes

- **Owner (admin listener):**
  - `GET /api/v1/settings/list`
  - `GET /api/v1/settings/value?key=…`
  - `PUT /api/v1/settings/value`
- **Supervisor (machine listener):**
  - `GET /v1/supervisor/settings/list`
  - `GET /v1/supervisor/settings/value`
  - `PUT /v1/supervisor/settings/value`

  These are authenticated with the supervisor bearer, which yields the real
  principal (global or project).

Why a supervisor route of its own and not the owner bridge:

- The bridge replaces the caller with the approving owner, which loses
  authorship (§2, item 5).
- `names_only` refuses every path without a project, so it would refuse
  project supervisors.

**Actor in the backend stores.** Backends whose tables reference `users(id)`,
such as `supervisor_control_operations.actor_id`, still get the approving owner
as their actor. The journal records the supervisor as the author and the owner
as `on_behalf_of`.

The three registry entries set both `owner` and `supervisor` routes
explicitly, so the `supervisor_full_access` bridge fallback
(`aq-command-registry/src/registration.rs`) does not apply to them.

**Grants.**

- `settings.list` and `settings.get` use `dashboard.read`.
- `settings.set` uses a new owner-only, non-grantable grant `settings.admin`.
- No agent route.

### 8.3 Journal and audit

`command_audit` keeps recording each call: the caller and the allow or deny
decision. It is not enough to know who changed what, so a new table is added:

`settings_journal`: `entry_id`, `recorded_at_ms`, `caller_kind` (`owner`,
`supervisor`), `caller_id`, `on_behalf_of` (the approving owner, for a
supervisor), `project_id` (for P), `key`, `unit`, `operation_id`, `reason`,
`previous_revision`, `revision`, `changed_fields` (key list), `value_digest`,
and `value` (the new value, only when it is non-secret and at most 16 KiB;
otherwise null).

- **When it is written.** One row is written per applied (not replayed) set.
  Where the backend can take the caller's transaction, the row is written in
  that transaction. Otherwise it is written right after the commit; a replay
  through the backend's own operation table then writes a missing row.
- **Bounded.** The journal is a rolling record (architecture 0006). It keeps
  the newest N entries, and N is `global.store_limits.settings_journal_kept`
  (default 5000).
- **Readable.** It can be read as `global.settings_journal`.

**Owner visibility.** The owner reads the journal with `settings.list` and
`settings.get` on `global.settings_journal`. Whether a supervisor's change to a
`global` key should also notify the owner is part of Q4.

### 8.4 `aq_describe` and the published catalog

- **Describe.** `describe_settings` in aq-supervisor-host gains a branch for
  the three new names. It gives example requests for a document key, a field
  key and a create, plus the instruction to call `settings.list` first and
  echo `revision` as `expected_revision`.
- **Legacy names.** The `.show` to `.set` rewrite stays for the legacy names
  until they are removed.
- **Published catalog.** `protocol/commands/v1/commands.json` is regenerated.
  `published_settings_commands_match_the_registry` covers the new commands
  automatically, because they start with `settings.`.
- **Test update.** The describe test's `names.len() >= 24` and its `.set`
  assumptions change with the new branch.

## 9. Migration and deprecation

1. **Additive phase (increments 1–6).** The new commands appear. Every legacy
   command keeps working unchanged, except for one change: owner-write fields
   are refused to supervisors on the legacy path too (§6.3). Each legacy
   catalog entry gets
   `"replaced_by": {"command": "settings.get"|"settings.set", "key": "…"}`, a
   new optional field in `commands.json`, and its summary starts with
   "Deprecated: use settings.get global.node_limits".
2. **Deprecation phase (increment 7).**
   - **Describe.** `aq_describe` on a legacy name answers with the
     replacement.
   - **Supervisor prompt.** The supervisor goal text names `settings.*`.
   - **Docs.** `docs/operations/fleet-performance.md` and other docs that name
     legacy commands are updated.
   - **Admin nest.** The admin nest `/v1/supervisor/admin` keeps only its
     non-settings paths, the internal runs and the playbook source lifecycle.
     Its settings paths are already refused to project supervisors from
     increment 3.
3. **Removal phase (increment 8).** After one release with the deprecation
   notices, and with the owner's confirmation, these commands are removed:
   - the 24 `settings.<group>.show/set`
   - `internal.settings.*`
   - `routing.show`, `routing.set`, `routing.document.show`
   - `performance.delivery.*`
   - `intelligence.list`
   - `supervisor.set`
   - `session.manual.slots.set`

   `project.set` stays for creating a project at revision 0. Its binding edits
   are refused with a pointer to `settings.set project.<id>.binding`.
   `project.onboard` and `project.create` stay.

   The HTTP routes the dashboard uses are not removed.

The commands the new set replaces, with their keys:

| Legacy command | Replacement key |
|---|---|
| `settings.selection_defaults.*` | `global.selection_defaults` |
| `settings.profiles.limits.*` | `global.store_limits` |
| `settings.routing_document.*`, `routing.document.show` | none: `playbook.library.edit` and `playbook.library.compile` on `routing` |
| `settings.observation_limits.*` | `global.observation_limits` |
| `settings.node_limits.*` | `global.node_limits` |
| `settings.authoring_limits.*` | `global.authoring_limits` |
| `settings.source_retention_limits.*` | `global.source_retention_limits` |
| `settings.supervisor_document.*` | `global.documents.project_supervisor` |
| `settings.delivery_document.*` | none: `playbook.library.edit` and `playbook.library.compile` on `delivery` |
| `settings.delivery_limits.*` | `global.delivery_limits` |
| `settings.supervisor_limits.*` | `global.supervisor_limits` |
| `settings.global_supervisor_document.*` | `global.documents.global_supervisor` |
| `intelligence.list` | `settings.list prefix=global.intelligence.profiles` |
| `internal.settings.show/set`, `.operation.show` | `global.internal_work` (receipt by replay) |
| `routing.show`, `routing.set` | `global.routing.enabled` |
| `performance.delivery.show/set` | `project.<id>.delivery_reporting[.work_classes.<class>]` |
| `supervisor.set` | `global.supervisors.<id>` / `project.<id>.supervisor` |
| `session.manual.slots.set` | `project.<id>.manual_slots.<node_id>` |
| `project.set` (edit) | `project.<id>.binding` |

### 9.1 Tests

- **Registry** (aq-command-registry unit tests):
  - the three commands have owner and supervisor routes and no agent route
  - their params schemas
  - every legacy entry with `replaced_by` names a key the catalog has
- **Settings service** (aq-settings unit tests):
  - key grammar
  - a table-driven scope test over every class × caller × read/write
  - field merge
  - an owner-write field inside a unit-level set is refused to G
- **Catalog coverage.** This replaces
  `every_role_settings_value_route_has_show_and_set_commands` with the same
  idea over keys: every role-store route, value group and document kind has a
  key.
- **Database-backed tests** go in existing test binaries, one new module
  each (AGENTS.md "Build health"):
  - `it_server::settings_commands`: owner and global-supervisor list/get/set,
    fence, replay, `invalid_setting` naming fields, journal rows
  - `it_dashboard::supervisor_settings`: project-supervisor scope, refusals,
    the narrowed admin nest
- **Secret conformance** (increment 6): no `settings.get` answer contains
  configured secret bytes.
- **aq-supervisor-host:** the describe test for the new names.

## 10. Questions for the owner

Increment 1 does not depend on any of these. The others use the default stated
until the owner answers.

1. **Q1 — owner-write keys (§6.3).** Should the global supervisor be refused
   these writes, including on the legacy routes? Default: yes.
2. **Q2 — repointing a project.** Should a project's repository and Graph
   workspace references be `owner_write` rather than `project`? Default:
   `project`, as today, where the global supervisor can change them with
   `project.set`.
3. **Q3 — reference choices for a project supervisor.** May a project
   supervisor see the IDs of levels, roles and environments it may choose
   (`schema.enum`), though not their documents? Default: yes.
4. **Q4 — the journal.** Is the journal's retained value (new value up to
   16 KiB) acceptable, or should it keep digests only? Should a supervisor's
   change to a `global` key also notify the owner? Default: as specified, and
   no notification.
5. **Q5 — startup configuration.** Should a read-only, non-secret view of
   `config.toml` groups be added later as `global.config.*`? Default: no; out of
   scope.
6. **Q6 — viewers.** Should viewers get `settings.list` and `settings.get` for
   `global` keys? Default: no.
