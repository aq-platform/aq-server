# Cross-project task workspaces

File the task in the project that owns its acceptance criteria. The task keeps that Graph identity across attempts. Add the sibling projects whose source the task needs, and request a private PostgreSQL instance if its tests create databases.

For example, a terminal repair filed against the server can declare both requirements in its task creation payload. Substitute the actual dashboard project UUID.

```json
{
  "workspace": [
    { "target_project_id": "10000000-0000-4000-8000-000000000002", "access": "write" },
    { "service": "postgres" }
  ]
}
```

A running agent can first call `task.workspace.targets` to list requestable project UUIDs, labels, repository names, default branches and read/write access modes for its own task under current sharing rules. Legacy bindings without onboarding metadata return null repository and branch. Source resolution and revision fencing still run at request time.

A running agent can submit the same body with the scoped `task.workspace.request` command. Submit related requirements together so AQ checkpoints the current attempt once. The request is idempotent for the same inputs. The successor receives the approved workspace and a fresh database. Preserve any SQL setup in migrations or fixtures in source.

Each source in the response includes a `request_id`. An owner can retrieve the review item with `GET /api/projects/{target}/workspace-requests/{request_id}`. For a command submitted with an `operation_id`, the same attempt can use `aq operation show <operation-id>` to retrieve the recorded outcome, including the HTTP status and reason of a refusal.

## Target project policy

In the target project's existing execution binding, add an entry under `ceilings.permissions`. Set its `scope_reference` to `project:<home-project-uuid>`. Choose the narrowest operation that fits the relationship.

| Operation | Effect |
| --- | --- |
| `workspace.share.request` | The target project owner reviews each request for that home project. |
| `workspace.share.read` | The home project's tasks can read this repository automatically. |
| `workspace.share.write` | The home project's tasks can read and propose changes automatically. |

Combine `workspace.share.read` with `workspace.share.request` to allow reads immediately and require approval for edits. AQ resolves the target's configured source and records its repository identity, binding generation, project revision, and commit. A task ref and the target's delivery policy govern publication and review.

When a target binding changes and keeps the same repository, AQ reevaluates its read pins. A read share the target preauthorizes is approved. An owner-approved share stays approved while either binding still lets the home project ask. A pending read request that still needs review moves to the current binding and stays pending for its owner.

A revision-only edit updates the revision and keeps the pinned commit. A generation change re-pins eligible read sources to the target's current configured head once AQ verifies and retains it for the new generation. AQ checks after the binding write, on startup, and during periodic main sync passes. It records the previous and new generation and commit in `task_workspace_generation_repins`. Once all stale pins are current, the `workspace_expansion_binding_stale` hold clears automatically.

An approved read share otherwise keeps its pinned commit, with one exception. A task can have a read share of project P and a cross-project dependency on a task in P. When Graph reports that dependency satisfied, AQ assembles the next offer for the task and re-pins the share to P's current configured head first, which is P's synced main for a delivery-enrolled project. That head is resolved, verified and retained like a new request's, so the attempt's checkout contains the delivered change. Repository, binding generation and access stay the same, so no owner decision is needed. AQ does not move the pin while a live attempt holds the task, and each dependency moves a share once. AQ records the previous and new commit, the dependency's task and edge, and the delivering merge (when AQ delivered it) in `task_workspace_dependency_advances`. A share with no dependency on its project keeps its pin until an owner refresh. `attempt.show` lists the checkouts an attempt was offered with and their pinned commits under `workspace_sources`.

A replacement repository or a write pin from an earlier generation requires a new `task.workspace.request`. If the current binding policy no longer shares a read source, the old pin stays held. Restore sharing to let AQ recheck it, or submit a new request once the policy permits it. A revision-only stale read pin may also qualify for [owner reapproval](workspace-binding-owner-approval.md) if the current policy still lets the home project ask.

The home project's binding can also allow its tasks to request a named target. Set `scope_reference` to `project:<target-project-uuid>` on the home binding. `workspace.share.read` makes reads requestable, and `workspace.share.request` makes reads and writes requestable. The target owner reviews those requests unless the target binding already preauthorizes the requested access.

The home checkout remains at `/aq/work`; sibling sources appear under `/aq/projects/<target-project-uuid>`. The agent works with source files. The worker handles Git credentials, transport and return of changed files. Use the sandbox-provided `DATABASE_URL` directly. On a development machine with PostgreSQL server tools installed, `scripts/with-test-db COMMAND [ARG ...]` runs a command against its own socket-only cluster and removes the cluster on exit.

## Worker and environment setup

Docker-local workers with node Git and a private state-directory mapping advertise workspace support when polling. The managed worker launcher derives that mapping from its own state bind. When using the Compose worker overlay, set `AQ_WORKER_DAEMON_STATE_ROOT` to the location where the dedicated sandbox daemon can read the worker's journal volume. That path must identify the same underlying directory mounted at `/state` in the worker container. A machine without that mapping can continue to run ordinary tasks.

Enable `project_environments` to admit catalog versions. An environment that advertises `postgres` must have PostgreSQL server and client tools installed. The template builder checks those binaries, and the sandbox runs a SQL readiness query before starting the harness. Other toolchain requirements use the existing task `needs` and environment `provides` mechanism.

On a template build host, use the bundled worker revision to run `aq-worker template build "$recipe_json" --build-config "$builder_json" --output "$output_dir"`. Use a pinned AQ OS parent and the reviewed PGDG PostgreSQL 17 server and client packages. The builder scans the OCI image before adding it to the allowlist. Installations running a Host12 delivery playbook with `environment.build` and `environment.admit` can use its project recipe flow.

### Admit a reviewed prebuilt image

An installation owner can admit a prebuilt image on the admin listener with
`POST /api/environments/admit`. First review the build provenance, scan, and
PostgreSQL and harness preflight for the exact OCI digest. Use the existing
owner session and send `X-AQ-Request: 1`. The request names an unqualified
environment ID (lowercase letters, digits and hyphens, starting with a letter
or digit, up to 64 bytes), an explicit version, and a durable review reference
in `evidence`. Use a different ID from the configured AQ build base.

For example, from the authenticated admin origin, substitute the reviewed
digest, repository, evidence reference and installed harness version before
running this request. List each reviewed Docker-local harness and its exact
CLI version.

```js
const digest = "sha256:<reviewed-manifest-hex>";
const admission = {
  operation_id: crypto.randomUUID(),
  evidence: "<retained-review-reference>",
  environment: {
    id: "postgres17-canary",
    version: "2",
    image: `registry.example/aq/postgres17-canary@${digest}`,
    digest,
    provides: ["postgres"],
    harnesses: [{ harness: "codex", version: "<installed-cli-version>" }]
  }
};
const reply = await fetch("/api/environments/admit", {
  method: "POST",
  headers: { "Content-Type": "application/json", "X-AQ-Request": "1" },
  body: JSON.stringify(admission)
});
if (!reply.ok) throw new Error(await reply.text());
const receipt = await reply.json();
```

Keep the request and receipt. Replaying the same operation as the same owner
returns the original receipt. A changed request under that operation ID or
changed environment content at the same ID and version returns HTTP 409. To
admit changed content, review it and use a new version and operation ID.
The receipt records `evidence` alongside `operation_id`, `audit_id`, the
authenticated owner, and the admitted metadata in the same transaction as the
catalog write. The audit row in `command_audit` contains the receipt at
`target->'receipt'`. The owner controls operator enrollment, project binding
updates, fleet activation and merge approval.

### Verify current-boot eligibility

1. Read `GET /api/environments/postgres17-canary/2` as owner and compare the
   image, digest, capabilities and harness versions to the receipt. From the
   enrolled worker, confirm that its authenticated
   `GET /v1/worker/environments` lists the exact ID, version, digest and
   definition reference.
2. Check the worker can pull and run that digest with its current Docker-local
   daemon, and that its configured, registry-qualified harness matches the
   admitted harness and CLI version. Confirm the worker reports the digest via
   `POST /v1/worker/environments/ready` after startup. The response's `ready`
   array contains only admitted digests. On the server, confirm the node's
   `environment_ready.digests` contains the digest and `reported_at` follows
   this worker startup. A saved `environment_ready` entry can survive a reboot.
3. Check that the worker's newly accepted inventory is unexpired and belongs
   to the currently running worker boot. With read-only database access, look
   up the node in `intelligence_node_snapshots`. Compare its `boot_id` to
   the current worker boot, inspect `snapshot.observed_at_ms` and
   `snapshot.expires_at_ms`, and find the qualified harness in
   `snapshot.harnesses` with the exact `environment` reference from the
   worker list. Check that the target project binding already allows
   `postgres17-canary@2` and the applicable harness. A worker must send a
   fresh inventory after reporting the image ready for placement to see it.

### Hosted Git and PostgreSQL 17 rollout (#774)

The hosted workspace rollout has its own prerequisites. Configure the
server's aq-git transport (`[delivery].git_http_socket` and source retention),
onboard the project repository and verify its execution binding. Use an
enrolled Docker-local worker with node Git enabled, the private state-directory
mapping described above, and workspace support (`AQ-Workspace-Expansion: 1`)
on its polls. Deploy the #774 workspace changes and their schema migration
before qualifying hosted Git and PostgreSQL 17 placement. The owner can
admit the image as soon as the admission API is deployed.
See [delivery enrollment](delivery-enrollment.md) for server setup.

When a task requests a workspace service, AQ keeps the role's configured or
previous environment when it provides that service. Otherwise it selects a
project-allowed environment that provides every task requirement while keeping
the same role, execution profile and permission ceilings.

The sandbox daemon must be able to run the environment's unprivileged agent
account. Rootless installations need a UID and GID mapping that includes this
account. For hosted qualification, run an approved task that checks out its
Git sources and executes `psql "$DATABASE_URL" -c 'SHOW server_version' -c 'SELECT 1'`
against the provisioned PostgreSQL 17 service.

## Agent Git history

For enrolled Git delivery, a DockerLocal worker with a Home Git checkout,
a daemon bind mapping and `AQ-Git-History: 1` can provide offline history
without a PostgreSQL service or a hosted boot mapping. The task's
`use_workspace_defaults: false` choice still applies. Ordinary automatic
history may yield to the task files if the snapshot cannot be staged.
The worker reports this to the agent. A route requiring `git_history`,
a hosted Git and PostgreSQL default or an explicit branch request requires
the snapshot.

Use the existing task labels to request branches before an offer.
For example, add `git-branch:release/foo` in the dashboard or use
`--label git-branch:release/foo` on task creation. Each label names one
exact short branch of Home. Use `git-branch:main` to require the standard
history. Branch names use letters, numbers, periods, hyphens, underscores
and slash-separated components. Patterns and try refs are refused.

AQ retains each additional branch through the current repository binding.
Its `allowed_refs` must include the full name, such as
`refs/heads/release/foo`. An unapproved request produces a readiness reason
on the requesting task. The owner or global supervisor can approve an existing
remote branch with `project.binding.refs.add` (`project.admin`):

```sh
aq run project.show --param project_id=<project-id>
aq run project.binding.refs.add --param project_id=<project-id> \
  --param operation_id=<new-uuid> --param expected_revision:=<revision> \
  --param branch=release/foo
aq run project.binding.refs.show --param project_id=<project-id>
```

Use the revision returned by `project.show`. Repeat an uncertain mutation with
exactly the same `operation_id` and arguments; replay is a no-op. A stale
revision returns `revision_conflict`. Patterns, invalid names and `aq-try/`
refs return `invalid_branch`; a missing remote branch returns `branch_not_found`
and the original approvals are restored. Retry after pushing it with a new
operation ID and the current revision.

`project.binding.refs.remove` takes the same arguments and removes an exact
approval. Removing `main` or the project's publication target returns
`protected_branch`. Both mutations preserve `allowed_targets`: they approve
source history only, never another publication destination. Binding generations
and project revisions advance when the binding changes. Held tasks re-evaluate
on the next scheduling pass; their existing `git-branch` labels need no edit.
Project supervisors can request approval from the owner or global supervisor,
but cannot perform these mutations.

An offer freezes the approved heads and handles. Changing a label
or advancing a branch cannot extend an existing offer.

### Retained results as verification input

A verification task can name a retained, unpublished result with
`git-result:<result id>` (the full lowercase result UUID). The offer pins
that result's exact head as `requested/results/<result id>` in
`/aq/git-source`. Use `git rev-parse requested/results/<result id>` to read it.
AQ only reads its own records and central aq-git retention. It does not publish,
enqueue or push the result, and it leaves any owner draft hold in place.
The result must belong to the project's current Home repository binding.
Its head must be retained by a central checkpoint receipt, because the
worker fetches pinned history by aq-git retention handle. The offer
checks with `retention.inspect` that the handle still holds the head.

Otherwise the task is held with `verification_result_unavailable`, whose
`reason` is one of the following:

- `result_not_found`: no recorded result of this binding names a confirmed
  head.
- `result_not_retained_by_handle`: only the result's task ref holds the
  head, so there is no handle to fetch it by.
- `retained_source_lost`: the checkpoint is not retained, or aq-git no
  longer holds the head under its handle.
- `git_service_unavailable`: AQ could not reach aq-git or its database.

The hold stays until an offer of the task is published.

### Pull request heads

For an owner-authored PR that AQ did not open, `pull_request_not_recorded`
points to `project.binding.refs.add`: have the owner or global supervisor
approve its Home branch, then replace `git-pr:<number>` with
`git-branch:<branch>`. This does not import fork heads.

A task that works on an open pull request (a rebase or repair of its branch)
names it with `git-pr:<number>`, the plain decimal pull request number. The
offer pins the pull request's head as `requested/pull/<number>` in
`/aq/git-source`. Use `git rev-parse requested/pull/<number>` to read it or
`git checkout requested/pull/<number>` in a verifier clone to check it out.
The pull request must be one AQ recorded for a task of the project's Home
repository. Its head is that task's branch (`aq/<task id>`). Central aq-git
syncs the branch from the forge and retains it at offer time, and the worker
fetches it by that retention handle. Nothing is pushed or published. For a
branch AQ did not open a pull request for, use `git-branch:<name>`.

Otherwise the task is held with `pull_request_head_unavailable`, and no
attempt starts. Its `reason` is one of the following:

- `pull_request_not_recorded`: AQ has no record of the pull request for a
  task of this project's Home repository.
- `pull_request_not_open`: the recorded pull request is closed or merged.
- `head_unavailable`: aq-git refused to retain the pull request's branch,
  for example because it no longer exists or the Home binding does not
  allow it.
- `git_service_unavailable`: AQ could not reach aq-git or its database.

The hold stays until an offer of the task is published.

The offline repository exposes `head`, `base`, the pinned default `main`
when present, `prepared` after startup integration and the granted
`requested/...` aliases. Only a Home writer with effective `source.write`
can use the commit channel's `merge` field. Standard delivery and the task
ref lease still govern publication.

Roll out the Git service with retained-ref upload-pack support, then the
worker and server. Check a read-only task and a writer on a standard
worker. Confirm history without PostgreSQL, refusal of a branch outside
the grant, two parents on a resolved merge, and a normal protected PR.
Verify a hosted PostgreSQL task still requests PostgreSQL. Older workers
retain their previous defaults and skip jobs requiring extra branches.

## Hosted Git history and PostgreSQL 17

The `aq-server` project defaults to a read-only Git history mount at
`/aq/git-source` and a private PostgreSQL 17 instance. Working files stay
under `/aq/work`. In the server's `[projects]` configuration,
`hosted_git_postgres_projects` overrides the list of project UUIDs that use
this default. The owner can set `use_workspace_defaults: false` in a
`task.needs.set` request to opt out for one task, and use `true` to restore
the project default. Existing sibling workspace and service requests still
apply. Include the task's explicit environment needs in that request if
they should continue to apply.

Use a container execution profile, enable Git delivery for the project,
and allow `postgres17-canary@2` in the project binding. Deploy an aq-worker
revision that supports `read_only_git` on a rootless multi-UID daemon.
The operator admits the reviewed PostgreSQL 17 template, configures the
node's Git Home and `workspace_bind_paths`, and qualifies the runtime as
`docker_local`. The worker must advertise Git workspace support, list the
exact admitted definition, and report its template digest ready on the
same boot.
AQ holds tasks with `hosted_workspace_capacity_unavailable` while these
requirements cannot be met.

Nodes qualify themselves; no operator list of node boots exists (the
retired `[projects.hosted_git_postgres_nodes]` section is read and
ignored). Set the project's `project.<id>.node_check` Setting to the
commands a node must pass, for example a toolchain and a PostgreSQL check.
The commands test the node. They must not build or test the project's main:
a broken main would then fail on every node. What agents run before handing
back is the separate `project.<id>.sandbox_check` Setting, which gates no
node.

After a new boot, a new worker build or a changed command list, the node
runs the commands in a sandbox set up as the attempt's would be. Each
sandbox setup (environment, resources, PostgreSQL) has its own result. A
pass the node already had stays valid while the new check runs, so a reboot
or a worker roll takes no node out of the project. A node that never passed
records `node_not_qualified` for the project's tasks until it does.

A failure shows the last 4 KiB of output and tells the project's supervisor
once when no node is qualified. A job the node cannot run (its commit cannot
be checked out, its environment is not held, the sandbox cannot be created)
is a failure with that reason. The node stops a check after
`project.<id>.node_check_limit_secs` seconds (default 600; 0 is no limit)
and reports that as a failure too. A failure runs again when the project's
main head moves, the node reboots or updates, or either Setting changes. To
run a failed check again at once, set `node_check_limit_secs` to another
value: passes are kept. A pass also ends the launch failure streak of the
node and harness. An empty list qualifies every node.

A poll from a node lacking one of these components records a poll decision
naming it, for example `hosted_workspace_bind_paths_unadvertised` or
`hosted_workspace_template_not_ready_on_boot`. For a retried task, that poll
records the hold only when no other node is admitted. Admission reserves no
slot. `task.admission.inspect` reports each node's `available_slots` from its
latest polls. It reports `hosted_workspace_no_idle_slot` when every admitted
node is busy. In that case, wait for a slot or add a node. See
`docs/investigations/hosted-workspace-placement-refusal.md`.

### Resolve a PostgreSQL environment identity conflict

An offer held with `hosted_environment_identity_conflict` references a
different definition from one AQ already retained under that name and
version. Changing workers cannot resolve this conflict. AQ records the
reason before requesting the Git export.

Migration 0296 handles the specific prebuilt `postgres17-canary@2` image
whose digest starts with `sha256:c98986ae`. When an earlier definition
names a different image, the migration copies the affected catalog entry
to the unused version `postgres17-canary@3`. It keeps the original
definition, receipts, jobs and project binding intact. It skips existing
version 3 definitions and bindings. The new entry uses exactly the same
image and capabilities. The worker reports the latest version and keeps
any version required by a running attempt.

1. Back up the database and project binding. Drain the affected worker
   and let current attempts finish.
2. Verify the catalog entries match in every field except version, including
   the complete image digest. Confirm a fresh report from the approved
   worker boot and both the new environment and its derived adapters in
   inventory. If either version is missing or the entries differ, leave
   the binding unchanged and investigate the conflicting definitions.
3. With the owner's approval, use the project binding command with its
   current revision to replace only `postgres17-canary@2` with
   `postgres17-canary@3` in `allowed_environments`. A binding that still
   allows version 2 keeps that pin. Restart scheduling for the drained
   worker and verify the original task receives one offer with the reviewed
   Git refs and PostgreSQL service.
4. To roll back, drain the worker, wait for affected attempts and restore
   the prior binding through a new guarded revision. Keep all catalog and
   receipt history. A conflicting version 2 remains held. After migration
   commits, the server must support state format 296. For a code rollback,
   deploy a compatible build that retains migration 0296. A format 295
   server will refuse the upgraded store.

### Admit desktop-pg for the PostgreSQL verifier

Owner decision `f8fc5fdb-6204-4c2f-a9b5-6314e6934741` revision 2 approves
`desktop-pg` for verifier `dc8e5f62-f481-4cf5-9c66-729c00000002` on node
`ce69353e-77d2-4c57-b83b-85bcc49b0af4`. Deploy this server change with
`project_environments` and migration 0305 independently of PR #784. Keep
queue hold `8ebdf093` and owner review in place throughout the verification.

Run the following as the authorized installation owner. Use the existing
authenticated owner HTTP configuration in `AQ_OWNER_CURL_CONFIG` and the
installation's read-only database access in `AQ_READONLY_DB`. Set `AQ_ORIGIN`
to the admin origin. Set `BOOT` to the approved node's current registered boot UUID
(`execution_nodes.state->'identity'->>'boot_id'`). Keep these receipts in the owner
incident record.

```sh
set -eu
PROJECT=a22afccc-d61a-5f77-aef8-9fd73311c68a
node=ce69353e-77d2-4c57-b83b-85bcc49b0af4
verifier=dc8e5f62-f481-4cf5-9c66-729c00000002
project_url="$AQ_ORIGIN/api/projects/$PROJECT"
evidence=$(mktemp -d)
uuid() { python3 -c 'import uuid; print(uuid.uuid4())'; }
owner() { curl --fail-with-body --silent --show-error --config "$AQ_OWNER_CURL_CONFIG" "$@"; }
send_json() { owner -H 'X-AQ-Request: 1' -H 'Content-Type: application/json' "$@"; }
owner "$project_url" > "$evidence/before.json"
owner "$AQ_ORIGIN/api/human/projects/$PROJECT/tasks/$verifier/work" > "$evidence/work-before.json"
```

Confirm AQ still shows the verifier unstarted and the project binding allows
`postgres17-canary@3` and the approved node. Confirm that node is already
qualified for hosted Git and Docker-local PostgreSQL 17 and has reported the
reviewed template digest on that boot. The catalog operation checks the
project and boot, and copies the reviewed image and its harnesses from `@3`
to the unused `@4` identity with the additional label. The receipt records
the actor, node, boot, binding revision, template digest and operation UUID.
Submit the same body to recover the receipt after a lost response. A version
conflict requires operator review of the occupied identity.

```sh
jq -e --arg project "$PROJECT" '.binding.project_id == $project and
    (.binding.allowed_environments | index("postgres17-canary@3") != null)' "$evidence/before.json"
jq --arg op "$(uuid)" --arg node "$node" --arg boot "$BOOT" \
  '{operation_id:$op, expected_revision:.revision, node_id:$node, boot_id:$boot}' \
  "$evidence/before.json" > "$evidence/admit.json"
send_json --data-binary "@$evidence/admit.json" "$project_url/environments/desktop-pg" > "$evidence/admitted.json"
```

Let the approved worker perform its normal template and inventory refresh.
Capture the exact definition and derived adapter references from the
accepted inventory. Confirm the snapshot is fresh, the registered and
reported boots match `BOOT`, the worker is online inside the configured
`offline_after_secs` window, and the ready digest equals the admission receipt.
The expected adapter version ends in `+postgres17-canary@4`, the harness
matches the verifier's approved profile, and the worker reports container
confinement and support for Git workspaces. Compare the definition reference
with the worker's normal `GET /v1/worker/environments` response on that node.

```sh
psql "$AQ_READONLY_DB" -v ON_ERROR_STOP=1 -v node="$node" -v boot="$BOOT" <<'SQL' > "$evidence/inventory.txt"
SELECT n.id, n.last_seen_at, e.state#>>'{identity,boot_id}' AS registered_boot,
       r.boot_id AS ready_boot, r.reported_at, r.digests, s.boot_id AS inventory_boot,
       s.sequence, s.revision, s.snapshot->'observed_at_ms' AS observed_at_ms,
       s.snapshot->'expires_at_ms' AS expires_at_ms,
       h->'harness' AS harness, h->'environment' AS environment, h->'adapter' AS adapter,
       h->'capabilities' AS capabilities
FROM nodes n JOIN execution_nodes e ON e.node_id=n.id
JOIN environment_ready r ON r.node_id=n.id AND r.boot_id=:'boot'
JOIN intelligence_node_snapshots s ON s.node_id=n.id AND s.boot_id=r.boot_id
CROSS JOIN LATERAL jsonb_array_elements(s.snapshot->'harnesses') h
WHERE n.id=:'node' AND n.revoked_at IS NULL AND e.state#>>'{identity,boot_id}'=:'boot'
  AND s.snapshot#>>'{target,node_id}'=:'node' AND s.snapshot#>>'{target,boot_id}'=:'boot'
  AND h#>>'{environment,id}'='postgres17-canary' AND h#>>'{environment,version}'='4'
  AND (s.snapshot->>'observed_at_ms')::bigint <= extract(epoch FROM now())*1000
  AND (s.snapshot->>'expires_at_ms')::bigint > extract(epoch FROM now())*1000;
SQL
```

Once that evidence is present, add the exact `@4` pin with the guarded
project binding API. The binding change refuses while the project has
outstanding offers or active attempts. Let those offers and attempts settle
through their normal path and retry with a current binding revision if it
has changed. Keep the existing `@3` pin for other hosted tasks.

```sh
jq --arg op "$(uuid)" '{operation_id:$op, expected_revision:.revision,
    binding:(.binding | .allowed_environments += ["postgres17-canary@4"])}' \
  "$evidence/before.json" > "$evidence/bind.json"
send_json --data-binary "@$evidence/bind.json" "$project_url" > "$evidence/bound.json"
owner "$AQ_ORIGIN/api/human/projects/$PROJECT/tasks/$verifier/work" > "$evidence/work-after.json"
```

Report live pickup only when AQ retains a Started receipt for the verifier
on the approved node with the reviewed `@4` definition. An eligible task,
an offer and a grant are separate milestones.

```sh
psql "$AQ_READONLY_DB" -v ON_ERROR_STOP=1 -v node="$node" -v task="$verifier" -v project="$PROJECT" <<'SQL'
SELECT a.attempt_id, s.node_id, s.operation_id,
       convert_from(s.receipt_bytes,'UTF8')::jsonb->'recorded_at_ms' AS started_at_ms,
       l.launch_manifest#>'{harness,environment}' AS environment
FROM profiled_started_receipts s JOIN execution_attempts a USING (attempt_id)
JOIN profiled_launches l USING (attempt_id)
WHERE a.task_id=:'task' AND s.node_id=:'node' AND l.launch_manifest#>>'{bindings,project_id}'=:'project'
  AND l.launch_manifest#>>'{harness,environment,id}'='postgres17-canary'
  AND l.launch_manifest#>>'{harness,environment,version}'='4';
SQL
```

For rollback, wait for the project's current offers and attempts to settle,
then remove only the `@4` pin using the current binding revision. Keep the
catalog entry and both receipts for audit. A server binary rollback must
still support migration 0305.

```sh
owner "$project_url" > "$evidence/rollback-from.json"
jq --arg op "$(uuid)" '{operation_id:$op, expected_revision:.revision,
    binding:(.binding | .allowed_environments -= ["postgres17-canary@4"])}' \
  "$evidence/rollback-from.json" > "$evidence/rollback.json"
send_json --data-binary "@$evidence/rollback.json" "$project_url" > "$evidence/rolled-back.json"
```

For a local server and dashboard from separate checkouts, build the dashboard with `pnpm build` and use `compose.dashboard.yaml` with `AQ_DASHBOARD_BUNDLE` set to the absolute path of its `dist` directory.

## Retained source and delivery

During delivery, AQ checks a completed read-only checkout against the
attempt's original grant. A later project revision can still use that input
as evidence if the exact request remains approved and the same repository
and binding generation remain enabled. This grants no new checkout access.
Writable targets still require a matching current revision.

The Docker-local worker setting `max_workspace_bytes` limits the combined
size of the home and sibling source trees. The worker checks that total before
staging the sources into the sandbox.

A fresh worker can fetch a pinned commit after its branch moves. AQ first
tries the normal Git checkout. When the commit is absent, AQ serves a retained
bundle for that repository, binding generation and commit. Repeated downloads
reuse the bundle. The source-retention limits `max_bundle_bytes` and
`max_staging_bytes` (the Settings value `source-retention-limits`) bound the size of an export and the workspace bundle
reservations. These bundles currently have no automatic eviction. Capacity
exhaustion can delay tasks that need a new bundle.

Before rolling a worker back to a build that predates workspaces, let it finish
its outstanding workspace attempts and reconcile their journal records. The
new worker can read earlier reservations. Older workers reject reservations
that declare `workspace_required`. Preserve the journal if recovery is needed.

After an attempt returns changes, inspect the retained heads for the home
project and its siblings. The owner can record a combined test run and verify
delivery against each changed project's policy. See the
[workspace delivery operations](../implementation/task-workspace-delivery.md)
for request bodies and the conditions that allow the home task to complete.
