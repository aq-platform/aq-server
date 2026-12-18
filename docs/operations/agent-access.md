# AQ-06 agent credentials and graph reads

Enable `[agent_access]` with `graph_url` (an HTTP origin), `graph_token_file`
(a private regular file containing an ordinary workspace service credential), and
`credential_ttl_ms` (1000–120000, default 120000). Startup validates configuration
and builds one HTTP client. There is no admin fallback and no graph credential
is returned to workers. Operators must provision an ordinary graph principal;
AQ does not infer or upgrade the privilege class of an opaque upstream token.

The trusted owner provision endpoint is `POST /api/agent-access/provision` with
`{attempt_id, profile, context}`. Profile and ContextSnapshot are API-01 objects.
The active attempt's frozen `ExecutionSpec.bindings.graph` must already name
exactly these profile/context digests and profile identity/revision, plus the
workspace. Project, node, boot, task, session and generation come from central
execution records. Existing fixture-only specs cannot confer this authority.
AQ-08's future scheduler must resolve and seal these bindings before launch;
this owner interface supplies trusted provisioning until that exists. Repeating
identical provision is safe; a changed profile/context requires a new attempt.
`POST /api/agent-access/{attempt}/revoke` permanently closes that authority.

The enrolled assigned node calls `POST /v2/worker/agent-session` with
`{identity, attempt, expected_credential_version}`. The first expected version is
0. A successful response contains `{api_version:1, token, context}`; `context` is
API-01 ContextResponse. Store the token privately. Only SHA-256 verifiers persist
centrally. Issuance serializes on node, attempt and binding rows and checks live
registration, generation, cancellation, revocation and grant expiry after locks.
Credential expiry is bounded by both the current grant and configured TTL.

Issuance uses an explicit version compare-and-swap. Replaying a request for an
old version yields `id_conflict` and never silently rotates the current token.
A lost issuance response has an unknown delivery outcome: plaintext cannot be
recovered. An authenticated assigned node may explicitly request rotation with
the next expected version; that invalidates the previous verifier. This is not
an idempotent plaintext-token recovery endpoint. WRK-05's token-file launch and
client retry integration remain separate work.

`GET /v1/agent/context` and `POST /v1/agent/graph/read` provide scoped reads.
Every read authenticates current central authority before dispatch and again
before responding, including immutable launch-context reads. Node, owner and
upstream service credentials cannot substitute for `aqa_` session credentials.
[AQ-07 durable mutation routes](graph-mutations.md) and [AQ-11 messaging routes](messaging.md) add separately authorized operations.

The read gateway validates API-01 shapes, unknown fields, duplicate JSON keys,
UTF-8 lengths, integer revision tokens and canonical digests. It projects nodes,
edges, historical nodes and history entries through the authorized scope;
upstream errors, metadata, provenance and actor fields are never forwarded.
Search/history filter before paging, with opaque centrally stored cursors bound
to attempt, credential version, authority revision and exact query/budget.
Rotation invalidates cursors. Per-attempt live cursors are capped at 128.
Cursors (graph reads and node operation recovery) start with `aqc_`. Only agent
credentials start with `aqa_`, because aq-worker refuses agent output holding
an `aqa_` credential shape. The server looks a cursor up by the verifier of the
whole string and never checks its prefix, so an `aqa_` cursor issued before the
change still works until it expires.

Scans, response bytes, upstream calls and request duration are bounded. A context
or relationship scan may return explicit partial coverage with no continuation;
it never asserts global absence. Search/history scan at most eight pages per
call. Historical unavailable relationships remain null and unavailable. Confirmed AQ-07 findings can receive creation-derived read grants when the frozen
profile permits them; the include-created flag alone grants no record, and unknown
operations or unapplied draft tasks confer no derived read permission.

Run unit and PostgreSQL tests with `cargo test -p aq-server --lib agent_access`
and `cargo test -p aq-server --test agent_access` using a disposable DATABASE_URL.
`python3 scripts/test-agent-graph.py` additionally runs all six gateway read shapes
against the selected qualified graph image, using an ordinary writer token and
synthetic hidden-canary records. It reuses API-01's disposable setup/cleanup,
checks the pinned image identity, and does not rewrite retained fixtures.

Response limits cover the full serialized ContextResponse and issuance envelope,
including profile/binding/credential metadata. Provision reserves maximum
credential-version widths; issuance checks its response before committing any
new verifier. Upstream responses must carry `X-AQ-Graph-API-Version: 1`.

## Playbook draft-task access

Configure draft access by the `kind` passed to `work.ensure`. The following
settings belong to a project's entry in `profiled_execution.projects`.

```toml
[profiled_execution.projects.agent_grants.by_work_kind.investigation]
max_created_tasks = 0

[profiled_execution.projects.agent_grants.by_work_kind.spec_ingestion]
max_created_tasks = 30

[profiled_execution.projects.agent_grants.by_work_kind.fidelity_review]
max_created_tasks = 10
edit_drafts = true
```

The limit counts tasks per attempt across `task.create` and
`task.graph.create`. A zero limit removes task creation grants. The
project-wide grant ceiling and creator inheritance also apply. Kinds without
an entry use the usual grants, including the default limit of five tasks.

Draft creation requires a parent in the attempt's own task subtree or in the
subtree rooted at the task subject recorded by `work.ensure`. For
`task.graph.create`, supply `expected_version` with the project revision
and a `tasks` array. Each task specifies a new UUID, `title`, `parent_id`,
`task_state: "draft"` and optional labels. A task may use another new task in
the same batch as its parent. The optional `edges` array takes edge UUIDs,
`source` and `target`. Each edge means that the source blocks the target,
and both must be tasks in the batch. The batch is applied atomically.

With `edit_drafts = true`, the attempt can call `task.edit`,
`task.dependency.add`, `task.dependency.remove` and `task.cancel` on drafts
in that scope. Both endpoints of a dependency must be in-scope drafts. Supply
the current task `expected_version`, plus `blocker_id` for adding a
dependency or `edge_id` and `edge_version` for removing one.

Use `aq commands` to see the attempt's available commands. Invoke the task
actions through `aq run <command>` or the equivalent `aq task …` commands.
When delivery is uncertain, use `aq operation show <operation_id>` with the
original ID.

### Dependency project scope

`task.dependency.add` supports blockers in the dependent task's project only.
Cross-project links use the explicit supervisor commands or owner API below. Owner and supervisor callers receive HTTP 422 with the non-retryable
code `blocker_not_in_project` if the blocker ID is absent from that workspace or
is assigned to another project. A genuinely missing blocker receives the same
code; it does not assert that the ID exists elsewhere. Resolve or create the
local blocker before retrying with a new operation ID.
This refusal also applies with `resume_held=true`: no edge or dependency intent
is recorded and no hold is released.

### Cross-project dependencies

Supervisors use `task.dependency.cross_project.add` and
`task.dependency.cross_project.remove` through `aq run` (also listed by
`aq_discover`). Both take `project_id`, `task_id`, `expected_version` (the
subject task's decimal revision), and an `operation_id`. Add also takes
`blocker_project_id` and `blocker_id`; remove takes `edge_id`. Global supervisors
may select any bound subject project; project supervisors may change only a
subject in their own project, including a blocker in another project.

For example:

```sh
aq run task.dependency.cross_project.add \
  --param project_id=<subject-project> --param task_id=<subject-task> \
  --param expected_version=1 --param blocker_project_id=<blocker-project> \
  --param blocker_id=<blocker-task> --reason 'Wait for prerequisite'
```

Use the command's `reason` for the audit record. Add accepts `resume_held: true`
with the same semantics as `task.dependency.add`: only a resumable limit hold
qualifies, the edge is confirmed before the override is recorded, and the
stopped attempt retains its claim until replacement. Refusals release no hold.
Each operation is audited and replays under its original ID; after an uncertain
response, use `operation.show` with that ID. Refresh the subject revision before
a new operation. Graph remains responsible for cycles, duplicates, task state,
and readiness when the remote blocker completes.

With an owner account, use the dashboard, the CLI (`aqv2 tasks dependencies show|list|add|remove`; see
[`crates/aqv2/README.md`](../../crates/aqv2/README.md#cross-project-dependencies)) or `/api/human/projects/{project_id}/tasks/{task_id}/cross-project-dependencies`.
The endpoint requires a configured Graph server with migration 0013. Local project supervisors and task agents cannot read the other project's tasks through these routes.

GET lists incoming blockers and outgoing dependents in `items`. The page also includes the current task `version` as a decimal string, `can_add`, and `next_cursor` (UUID or null).
GET `/api/human/projects/{project_id}/cross-project-dependencies` lists edges across a project with the local `task_id` on each item. For either route, follow `?cursor={next_cursor}` until null. Each response holds up to 64 edges.

An incoming row has the following shape when the owner can see both projects.

```json
{
  "edge_id": "81395dba-47d4-489f-acc0-f41a72892725",
  "direction": "incoming",
  "satisfied": false,
  "other": {
    "project_id": "d132e712-21c7-4da6-a8ae-a6cf0ec4f46c",
    "project_name": "Graph",
    "enabled": true,
    "task_id": "f831e71d-33fb-47e3-a512-b04413e8423e",
    "title": "Publish the interface",
    "task_state": "active"
  }
}
```

For a write, POST JSON with `X-AQ-Request: 1` to the task route, using the dependent's project, task ID and current version. Adding requires two enabled projects, an open dependent without a live claim, and an available blocker in the other project. Both tasks must have matching `aq:project_id` metadata.

```json
{
  "action": "add",
  "operation_id": "a37a7777-35ed-455e-aa5d-0137a7f2e38b",
  "expected_version": "3",
  "blocker_project_id": "d132e712-21c7-4da6-a8ae-a6cf0ec4f46c",
  "blocker_id": "f831e71d-33fb-47e3-a512-b04413e8423e"
}
```

To remove an incoming dependency, use its edge ID from the successful write or GET.

```json
{
  "action": "remove",
  "operation_id": "1015c903-6987-4e08-9656-f7f067f1987b",
  "expected_version": "4",
  "edge_id": "81395dba-47d4-489f-acc0-f41a72892725"
}
```

A successful write returns the edge ID and updated version. Reuse the identical operation and request if the response was lost. If an edit conflicts with a live assignment, stale version, cycle or duplicate link, read the task again before deciding whether to retry.

The scheduler checks Graph readiness on discovery and again before granting execution. A prerequisite satisfies a dependency only while it is a completed task. Disabling or deleting a project never satisfies unfinished work. An unavailable endpoint appears as `other: null`, with the incoming edge still removable using the dependent's own permissions. The owner can see disabled projects but cannot add new links to them.
