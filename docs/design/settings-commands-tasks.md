# Settings commands: implementation task specs

Task c3e6a9b2, under epic a1c4e7f0. This file turns each increment of
[settings-commands-impl-plan.md](settings-commands-impl-plan.md) into a task
spec. The design is [settings-commands.md](settings-commands.md). The project
supervisor creates the tasks from this file, under epic a1c4e7f0. Worker agents
cannot create tasks under the epic or set `story_points`.

## How to read this file

- **Key.** S1 to S8 are increments 1 to 8 of the plan, in the same order.
  `Depends on` uses these keys. When the tasks are created, add one `blocks`
  edge from each dependency to the task that depends on it.
- **Story points.** One point is one agent-day of the plan's estimate, rounded
  up to a whole number (story points are integers from 1 to 1000). The plan's
  estimate in days is given next to it.
- **Target project.** Every task is in **aq-server**. The plan says no
  increment needs another project. The dashboard keeps its REST routes, so
  there is no aq-dashboard task.
- **Intelligence level.** A suggestion from the levels in use
  (`standard-high`, `complex-high`, `deep-high`). The supervisor or routing may
  override it.
- **Initial state.**
  - `active`: S1 only. The owner needs to edit intelligence levels now, and
    S1 depends on none of the owner questions (design §10).
  - `draft`: S2 to S8. They wait for the owner's review of the design, in
    particular Q1 to Q3 (plan, "Activation"). S8 also needs the owner's
    confirmation after one release with the deprecation notices.
- **Every task's body** includes the plan's "Conventions for every increment".
  They are written out once here and repeated in each body as one line:
  - New code goes in the `aq-settings` crate or in the store crate that owns
    the backend. aq-server only mounts routes and registers backends.
  - New integration tests go into the existing binaries `it_server` and
    `it_dashboard` as new modules. No new test target.
  - `build-budget.toml` is not edited.
  - Checks before handoff: `cargo fmt --all --check`,
    `cargo clippy --workspace --all-targets --locked -- -D warnings`,
    `python3 scripts/migration_catalog.py` when a migration is added, and the
    touched test modules.
  - Any change to the command registry regenerates
    `protocol/commands/v1/commands.json`.
  - Error codes and shapes are those of design §7.1. Revisions are strings.

## Summary

| Key | Title | Points (days) | Level | Depends on | Initial state |
|---|---|---|---|---|---|
| S1 | Settings commands 1: core service and commands, with intelligence levels, roles and execution profiles | 3 (3) | complex-high | none | active |
| S2 | Settings commands 2: role-store value groups, field-level sets, owner-write keys | 2 (2) | complex-high | S1 | draft |
| S3 | Settings commands 3: project scope and project supervisors | 3 (3) | complex-high | S2 | draft |
| S4 | Settings commands 4: internal work, routing, supervisors, playbook sources, availability | 3 (2.5) | complex-high | S2 | draft |
| S5 | Settings commands 5: swarm, providers, workers, notification routes | 3 (2.5) | standard-high | S2 | draft |
| S6 | Settings commands 6: credential presence and secret conformance test | 1 (1) | complex-high | S5 | draft |
| S7 | Settings commands 7: deprecate legacy commands, retire the admin nest's settings paths | 2 (1.5) | standard-high | S2, S3, S4, S5, S6 | draft |
| S8 | Settings commands 8: remove the legacy commands | 1 (1) | standard-high | S7 (plus one release and the owner's confirmation) | draft |

Total: 18 points (the plan's 16.5 days, "about 17", rounded up per task).
S3, S4 and S5 can run in parallel once S2 has merged.

Dependency graph (from the plan):

```text
S1
├── S2
│   ├── S3
│   ├── S4
│   └── S5
│        └── S6
└──────────── S7  (needs S2, S3, S4, S5, S6)
               └── S8  (needs S7, one release, owner OK)
```

---

## S1 — Settings commands 1: core service and commands, with intelligence levels, roles and execution profiles

- **Key:** S1
- **Target project:** aq-server
- **Story points:** 3 (plan: 3 days)
- **Intelligence level:** complex-high (new crate, migration, auth-scoped
  routes, fence and replay)
- **Depends on:** none
- **Initial state:** active (no owner review needed; the owner is blocked on
  editing a level's model, sol 6.1 to 6.2)

### Body

Implement increment 1 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, epic a1c4e7f0). This adds the
`settings.list`, `settings.get` and `settings.set` commands with their first
backend: intelligence levels, roles and execution profiles. Legacy commands
keep working.

Scope:

- **New crate `aq-settings`:**
  - key grammar and parser (design §5.1–5.2)
  - key-class model and scope check (§6.2), with the `owner_write` field list
    as data
  - the `Backend` trait (§8.1)
  - the catalog type, the field merge and the journal store
- **Migration** `settings_journal` (§8.3), rolling. The kept count is a new
  `StoreLimits` field, `settings_journal_kept` (default 5000, serde default, so
  stored values stay valid).
- **Role-store document backend** in aq-role-settings, over the existing
  `apply_referenced` path. Keys: `global.intelligence.profiles.<id>`,
  `global.roles.<id>` and `global.execution.profiles.<id>`. Create at
  `expected_revision` `"0"`, replace, and delete with `null`; a delete keeps
  the references check.
- **Routes:**
  - owner, on the admin listener: `GET /api/v1/settings/list`,
    `GET /api/v1/settings/value`, `PUT /api/v1/settings/value`
  - supervisor, on the machine listener: `/v1/supervisor/settings/list` and
    `/v1/supervisor/settings/value`, authenticated with the supervisor bearer
  - in this increment the supervisor route serves only the global supervisor;
    every key is `setting_forbidden` for a project supervisor
- **Registry:**
  - `settings.list` and `settings.get` (`dashboard.read`) and `settings.set`
    (new grant `settings.admin`, owner-only and not grantable), each with
    explicit `owner` and `supervisor` routes
  - `settings.set` params accept a top-level `reason`
  - regenerate `commands.json`
- **aq-supervisor-host `describe_settings`:** a branch for the three new names,
  with example requests for get, field set, document replace and create.
  Adjust its test so the legacy `.show`/`.set` assumptions apply only to the
  legacy names.
- **Operations note:** a short section in `docs/operations.md` on editing a
  level, for example `aq settings get global.intelligence.profiles.<id>`, then
  `aq settings set … --expected-revision`.

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` and the touched test modules; regenerate
`commands.json`; error shapes per design §7.1, revisions are strings.

### Acceptance criteria

1. **Owner and global supervisor can edit a level.** The owner and the global
   supervisor can each run `settings.get
   global.intelligence.profiles.standard-high`. The answer has the Markdown,
   the parsed fields and the revision. Changing a candidate's model in the
   Markdown and sending it with `settings.set` at that revision activates a new
   snapshot. The answer has the new revision and the digest, and a following
   get shows the new model.
2. **Fence and replay.** A `settings.set` with a stale `expected_revision` is
   refused with `stale_revision` and the current revision. Repeating a set with
   the same `operation_id` and request returns the first receipt with
   `replayed: true`. The same ID with a different value is refused with
   `operation_conflict`.
3. **Invalid documents.** An invalid document (for example an unknown harness)
   is refused with `invalid_setting`. Each problem names the key and the
   parser's message, and nothing is stored.
4. **Create and delete.** Creating `global.intelligence.profiles.<new>` at
   `"0"` works. Deleting a level that a project binding names is refused with
   the reference named.
5. **Listing.** `settings.list prefix=global` lists every intelligence level,
   role and execution profile, each with its revision. `settings.list` from a
   project supervisor returns no keys, and its get and set are refused with
   `setting_forbidden`.
6. **Journal and audit.** Every applied set writes one `settings_journal` row.
   For the global supervisor the row has `caller_kind=supervisor`, the
   supervisor's actor, `on_behalf_of` the owner, and the reason. A replay
   writes no second row. `command_audit` still records each call.
7. **Describe.** `aq_describe settings.set` returns a request schema and an
   example that validates against it.
8. **Tests and checks.** Unit tests in aq-settings: grammar, the class × caller
   matrix, and merge. `it_server::settings_commands` covers 1–6. The registry
   tests cover routes and schemas, and the published catalog test passes.

---

## S2 — Settings commands 2: role-store value groups, field-level sets, owner-write keys

- **Key:** S2
- **Target project:** aq-server
- **Story points:** 2 (plan: 2 days)
- **Intelligence level:** complex-high (owner-write enforcement on two paths,
  transactional field merge)
- **Depends on:** S1
- **Initial state:** draft (owner review of the design, Q1)

### Body

Implement increment 2 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, epic a1c4e7f0). This covers every
role-store value group, field-level sets and `owner_write` enforcement on both
the new and the legacy path.

Scope:

- **Backend for every role-store value** (design §3.1):
  - `global.selection_defaults`, `global.store_limits`,
    `global.profiles_snapshot` (read-only)
  - `global.documents.{routing,delivery,project_supervisor,global_supervisor}`
  - `global.{observation,node,authoring,source_retention,delivery,supervisor}_limits`
  - `global.environment_limits` behind `project_environments`
  - each with field keys taken from the store's own types
- **Field-level sets.** Read the unit, replace the field and write the whole
  unit in one transaction at `expected_revision`. Groups that merge partially
  today keep merging at the unit level.
- **`owner_write` enforcement:**
  - on the new surface, for the fields in design §6.3
  - on the legacy path: the bridge and the `settings.supervisor_limits.set` /
    `settings.global_supervisor_document.set` handlers refuse a
    supervisor-originated request that changes an owner-write field, with
    `setting_forbidden`; writes of the other fields still pass
- **Legacy catalog entries.** The 24 legacy `settings.<group>.*` entries get
  `replaced_by` (a new optional field on `CommandSpec` and in `commands.json`).
  Their behaviour is unchanged.
- **Catalog coverage test.** Every role-store value route and document kind has
  a key. This replaces the route-pair check of
  `every_role_settings_value_route_has_show_and_set_commands` for the new
  surface; the old test stays until increment 8 (S8).

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` if a migration is added, and the touched test
modules; regenerate `commands.json`; error shapes per design §7.1, revisions
are strings.

### Acceptance criteria

1. **Field set.** `settings.set global.supervisor_limits.digest_interval_ms`
   changes only that field. The other stored fields, including ones the caller
   did not send, are unchanged. The unit revision advances.
2. **Field problems are named.** An out-of-range field is refused with
   `invalid_setting` naming `global.supervisor_limits.<field>` and its range.
   Several bad fields in one unit set are all named.
3. **Owner-write on the new surface.** As the global supervisor, setting
   `global.supervisor_limits.server_restart_enabled` is refused with
   `setting_forbidden` (needs `owner`). So is a unit-level set that changes it.
   A unit-level set that leaves it unchanged succeeds.
4. **Owner-write on the legacy path.** As the global supervisor,
   `settings.supervisor_limits.set` with `server_deploy_enabled` changed is
   refused. The owner can still set it on both paths.
5. **Coverage.** `settings.list prefix=global depth=fields` shows every field of
   every role-store group. The coverage test fails if a role-store route or
   group lacks a key.
6. **Published catalog.** Every legacy `settings.*` entry in `commands.json` has
   a `replaced_by` with a key the catalog resolves.

---

## S3 — Settings commands 3: project scope and project supervisors

- **Key:** S3
- **Target project:** aq-server
- **Story points:** 3 (plan: 3 days)
- **Intelligence level:** complex-high (authorization boundary for project
  supervisors)
- **Depends on:** S2
- **Initial state:** draft (owner review of the design, Q2 and Q3)

### Body

Implement increment 3 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, epic a1c4e7f0). This adds the
`project.<id>.*` keys and serves project supervisors on the supervisor routes,
with the delegable read/write split of design §6.2.

Scope:

- **Backends:**
  - `project.<id>.binding` and its fields (design §5.4), over the existing
    binding put. That keeps its revision, external verification, role-store
    reference checks and history row.
  - `project.<id>.delivery_reporting` and `.work_classes.<class>`, with `null`
    restoring inheritance and `effective` / `inherited_from` on get
  - `project.<id>.manual_slots.<node_id>`
  - `project.<id>.supervisor` (read)
  - `project.<id>.state` (read-only)
- **Project supervisor on the supervisor routes:**
  - list and get its own `project.<id>.*`
  - set the `delegable` keys
  - everything else is refused or not listed (design §6.2)
- **Reference choices.** `schema.enum` on reference fields
  (`default_intelligence`, `default_role`, `role_notes` keys,
  `default_environment`), following Q3.
- **Narrow the admin nest.** Refuse `/v1/supervisor/admin` settings paths to
  project supervisors: routing, the routing document, intelligence profiles,
  internal work, source-retention limits, and writes to playbook sources.
- **Fix** the `session.manual.slots.set` schema maximum (8 against 1024 in the
  handler).
- **Test module** `it_dashboard::supervisor_settings`.

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` if a migration is added, and the touched test
modules; regenerate `commands.json`; error shapes per design §7.1, revisions
are strings.

### Acceptance criteria

1. **Delegable write.** Project supervisor X can get `project.X.binding`.
   Setting `project.X.binding.default_intelligence` to an existing level
   succeeds and writes a binding history row. The journal row has
   `caller_kind=supervisor`, the supervisor and `project_id` X.
2. **Non-delegable write.** Project supervisor X setting
   `project.X.binding.allowed_environments` or `.ceilings.wall_time_ms` is
   refused with `setting_forbidden` (needs `global_supervisor`). Setting any
   `project.Y.*` or `global.*` key is refused, and `settings.list` shows
   neither.
3. **Delivery reporting.** Project supervisor X can set and restore
   `project.X.delivery_reporting.work_classes.<class>`. A get shows the
   effective value inherited from the project default.
4. **Unknown reference.** Setting `default_intelligence` to an unknown level is
   refused with `invalid_setting`, which names the field and lists the valid
   IDs.
5. **Global supervisor and owner.** They can set every non-read-only
   `project.<id>.*` key for any project.
6. **Admin nest narrowed.** A project supervisor's `PUT
   /v1/supervisor/admin/api/settings/intelligence-profiles/<id>` is refused.
   The global supervisor's still works until increment 7 (S7).

---

## S4 — Settings commands 4: internal work, routing, supervisors, playbook sources, availability

- **Key:** S4
- **Target project:** aq-server
- **Story points:** 3 (plan: 2.5 days)
- **Intelligence level:** complex-high (five backends, a migration adding a
  revision fence to routing, operation-ID replay on the source edit route)
- **Depends on:** S2
- **Initial state:** draft (owner review of the design)

### Body

Implement increment 4 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, epic a1c4e7f0). This adds backends for the
global stores outside the role store: internal work, routing, supervisors,
playbook sources and availability.

Scope:

- **Internal work.** Backend for `global.internal_work`, with
  `.default_profile_id` and `.overrides.<purpose>`.
- **Routing.** `global.routing.enabled`. Add the missing fence: a migration
  adds `revision`, `updated_by` and `updated_at_ms` to `routing_state`, plus a
  `routing_state_operations` receipt table. The legacy `routing.set` keeps
  working without a fence: it applies at the current revision.
- **Supervisors.** `global.supervisors.<conversation_id>` (`enabled`,
  `intelligence_profile`) over the `supervisor.set` handler. The global
  supervisor's own entry is `owner_write`.
- **Playbook sources.** `global.playbooks.sources.<id>`: read the source, its
  document and the playbook in effect. Set only `.markdown`, over
  `playbook.source.edit`. Pass the operation ID through; the source edit route
  gains optional operation-ID replay.
- **Availability.** `global.availability.available` over
  `swarm.availability.set` (`owner_write`).

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `python3 scripts/migration_catalog.py` (this increment adds a
migration), and the touched test modules; regenerate `commands.json`; error
shapes per design §7.1, revisions are strings.

### Acceptance criteria

1. **Internal work.** `settings.set
   global.internal_work.overrides.result_processing` changes that purpose only.
   `internal.settings.show` shows the same value and revision.
2. **Routing.** `settings.set global.routing.enabled` at a stale revision is
   refused with `stale_revision`. Turning it on while no routing playbook is
   active is refused with `invalid_setting` and the existing reason. The
   journal names the caller.
3. **Supervisors.** The global supervisor can set a project supervisor's
   `intelligence_profile` to a level and candidate in the active snapshot.
   Setting its own entry is refused with `setting_forbidden`.
4. **Playbook source.** A `.markdown` set on a playbook source starts authoring,
   as `playbook.source.edit` does. Its `commands` and `events` fields are
   `read_only_setting`, with `use` naming `playbook.source.register`.
5. **Availability.** As the global supervisor, a set of
   `global.availability.available` is refused. As the owner it succeeds.

---

## S5 — Settings commands 5: swarm, providers, workers, notification routes

- **Key:** S5
- **Target project:** aq-server
- **Story points:** 3 (plan: 2.5 days)
- **Intelligence level:** standard-high (backends over existing stores and
  handlers, no new authorization model)
- **Depends on:** S2
- **Initial state:** draft (owner review of the design)

### Body

Implement increment 5 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, epic a1c4e7f0). This adds backends for
swarm limits, providers, workers and notification routes.

Scope:

- **Swarm.** `global.swarm` (`active_mode`, `normal`, `reduced`, `limits.*`).
  Field keys follow the natural keys:
  - `limits.provider_limits.<provider>`
  - `limits.cell_limits.<provider>.<level>`
  - `limits.supervisor_provider_limits.<provider>`
- **Providers.** `global.providers` with the composite revision
  `"<store>:<available>"` (design §7.1).
- **Workers.** `global.workers.default_slots`, `global.workers.machines.<key>`
  and `global.workers.nodes.<id>`.
- **Notification routes.** `global.notifications.routes.<route_id>`. The
  backend calls the existing route save, which requires the owner role, with
  the approving owner, as the bridge does today.

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` if a migration is added, and the touched test
modules; regenerate `commands.json`; error shapes per design §7.1, revisions
are strings.

### Acceptance criteria

1. **Swarm.** Setting `global.swarm.limits.cell_limits.anthropic.standard-high`
   changes that cell only. The swarm page (`dashboard.swarm`) shows the new
   limit.
2. **Providers.** A providers set with a revision whose available part is stale
   is refused with `stale_revision`. The current composite revision is in the
   answer.
3. **Workers.** Setting `global.workers.nodes.<id>.max_agents` uses the row's
   revision. A node that does not exist gives `unknown_setting`.
4. **Notification routes.** A notification route can be created, disabled and
   changed by key, with the existing 128-route bound enforced as
   `invalid_setting`.
5. **No project supervisor access.** None of these keys is listed or settable
   by a project supervisor.

---

## S6 — Settings commands 6: credential presence and secret conformance test

- **Key:** S6
- **Target project:** aq-server
- **Story points:** 1 (plan: 1 day)
- **Intelligence level:** complex-high (secret handling; the test is the
  guarantee that no answer leaks secret bytes)
- **Depends on:** S5
- **Initial state:** draft (owner review of the design)

### Body

Implement increment 6 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, epic a1c4e7f0). Credentials appear as
presence and state only, and a conformance test proves that no `settings.get`
answer contains secret bytes.

Scope:

- **Credential keys.** `global.credentials.<profile>`, presence and state only
  (design §6.4): id, kind, configured version, registry revision,
  `needs_reload`, last validation.
- **Refusals.** `settings.set` refuses with `secret_setting`, with `use:
  provider.credential.reload`.
- **Conformance test.** With test credentials whose secret bytes are built at
  run time, call `settings.get` on every key `settings.list depth=fields`
  returns, as the owner and as the global supervisor. Assert that no answer
  contains the secret bytes. Do not put credential-shaped literals in test
  files.

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` if a migration is added, and the touched test
modules; regenerate `commands.json`; error shapes per design §7.1, revisions
are strings.

### Acceptance criteria

1. **Presence answer.** `settings.get global.credentials.<profile>` answers
   with `present` and the state, and no `value`. `settings.set` on it is
   refused with `secret_setting`.
2. **Conformance.** The conformance test passes over every key of increments
   1–5. It fails if a backend starts returning a secret field.
3. **No project supervisor access.** A project supervisor gets no credential
   keys.

---

## S7 — Settings commands 7: deprecate legacy commands, retire the admin nest's settings paths

- **Key:** S7
- **Target project:** aq-server
- **Story points:** 2 (plan: 1.5 days)
- **Intelligence level:** standard-high (catalog metadata, describe text, docs,
  route removal)
- **Depends on:** S2, S3, S4, S5, S6
- **Initial state:** draft (owner review of the design)

### Body

Implement increment 7 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, §9, epic a1c4e7f0). Mark every legacy
settings command deprecated with its replacement key, point describe, the
supervisor goal text and the docs at `settings.*`, and remove the settings
paths from the admin nest.

Scope:

- **Legacy catalog entries.** Every legacy command in design §9's table gets
  `replaced_by`, and its summary starts with "Deprecated: use …".
- **`aq_describe`.** For a legacy name it returns the replacement key and an
  example `settings.*` request.
- **Supervisor goal text** (aq-supervisor-host `session/goal.rs`): say that
  settings are read and changed with `settings.list/get/set`.
- **Docs.** Update `docs/operations/fleet-performance.md` and any other doc
  naming a legacy command.
- **Admin nest.** Remove the settings paths from `/v1/supervisor/admin`:
  routing, the routing document, intelligence profiles, internal work and
  source-retention limits. Keep the internal runs and the playbook source
  lifecycle.

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` if a migration is added, and the touched test
modules; regenerate `commands.json`; error shapes per design §7.1, revisions
are strings.

### Acceptance criteria

1. **Replacement keys.** Every command in the §9 table has `replaced_by` in
   `commands.json`, and its key resolves in the catalog (registry test).
2. **Describe.** `aq_describe settings.node_limits.show` names
   `settings.get global.node_limits`.
3. **Admin nest settings paths.** Any `/v1/supervisor/admin/api/settings/*`
   request answers 404. The internal-run and playbook-source routes still work.
4. **Docs.** No operations doc tells the reader to use a deprecated command.

---

## S8 — Settings commands 8: remove the legacy commands

- **Key:** S8
- **Target project:** aq-server
- **Story points:** 1 (plan: 1 day)
- **Intelligence level:** standard-high (removal and test/catalog updates)
- **Depends on:** S7. Also needs one release with the deprecation notices and
  the owner's confirmation; these are not tasks, so record them as a note on
  the task rather than as an edge.
- **Initial state:** draft (owner review of the design, then the owner's
  confirmation after one release with the S7 notices)

### Body

Implement increment 8 of `docs/design/settings-commands-impl-plan.md` (design:
`docs/design/settings-commands.md`, §9, epic a1c4e7f0). Remove the legacy
settings commands from the registry. Do not start until S7 has been in one
release and the owner has confirmed the removal.

Scope:

- **Remove from the registry:**
  - the 24 `settings.<group>.show/set` and their `group!` macro
  - `internal.settings.*`
  - `routing.show`, `routing.set`, `routing.document.show`
  - `performance.delivery.*`
  - `intelligence.list`
  - `supervisor.set`
  - `session.manual.slots.set`
- **`project.set`.** Keep it for creation at revision 0. Refuse an edit with a
  pointer to `settings.set project.<id>.binding`.
- **Tests and catalog.** Remove
  `every_role_settings_value_route_has_show_and_set_commands` and the legacy
  branch of `describe_settings`, and regenerate `commands.json`.
- The REST routes the dashboard uses stay.

Conventions (plan, "Conventions for every increment"): new code in
`aq-settings` or the owning store crate; tests as new modules of `it_server` /
`it_dashboard`, no new test target; do not edit `build-budget.toml`; run fmt,
clippy, `migration_catalog.py` if a migration is added, and the touched test
modules; regenerate `commands.json`; error shapes per design §7.1, revisions
are strings.

### Acceptance criteria

1. **Removed names.** `aq commands` (owner and supervisor) lists none of the
   removed names. Invoking one answers `unknown_command`.
2. **`project.set`.** `project.set` at `expected_revision` 0 still creates a
   project. At a higher revision it is refused with a message naming
   `settings.set project.<id>.binding`.
3. **Dashboard unaffected.** The dashboard's Settings pages still load and
   save. Their REST routes are unchanged (`it_server` route inventory test).
