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

Combine `workspace.share.read` with `workspace.share.request` to allow reads immediately and require approval for edits. AQ resolves the target's configured source and records its repository identity, binding generation, project revision, and commit. Changing the target's binding invalidates the old authority. A task ref and the target's delivery policy govern publication and review.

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
and allow `postgres17-canary@2` in the project binding. In
`[projects.hosted_git_postgres_nodes]`, map each verified node UUID to its
registered boot UUID after qualifying the rootless multi-UID daemon and
deploying an aq-worker revision that supports `read_only_git`.
The operator admits the reviewed PostgreSQL 17 template, configures the
node's Git Home and `workspace_bind_paths`, and qualifies the runtime as
`docker_local`. The worker must advertise Git workspace support, list the
exact admitted definition, and report its template digest ready on the
same boot.
AQ holds tasks with `hosted_workspace_capacity_unavailable` while these
requirements cannot be met.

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

For a local server and dashboard from separate checkouts, build the dashboard with `pnpm build` and use `compose.dashboard.yaml` with `AQ_DASHBOARD_BUNDLE` set to the absolute path of its `dist` directory.

## Retained source and delivery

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
