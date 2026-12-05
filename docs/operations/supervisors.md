# Supervisors

Each enabled supervisor runs one persistent interactive CLI in its own
server-side container, with separate supervisor capacity. Owner chat contains
owner messages and explicit `supervisor.post` messages. Internal inbox mail and
periodic digests stay separate. The terminal is read-only.

The controller adopts a live tmux instance after restart, resumes a crashed CLI,
and renews context at idle points. Settings control digest and delivery limits,
crash-loop handling, context renewal, credential leases, and rolling retention.
Stop revokes credentials after proving tmux and the native UID's processes gone.

The global supervisor can also restart the AQ server itself (`server.restart`,
to reload credentials read at startup) and deploy a merged commit
(`server.deploy`). Both are off until the owner enables them in Settings and
need the host program described in [host-control.md](host-control.md).

## Local fleet manager

`scripts/supervisor-service-manager.py PRIVATE_CONFIG` is a trusted operator
service with Docker access. It creates only scope-labelled
`aq-ms1-supervisor-*` containers from a digest-pinned host image. Each has a
read-only root filesystem, private writable workspace/home/tmp, private PID namespace, 0.5 CPU, 2 GiB memory, 512 processes, a distinct durable
state volume, and no Docker socket. Routine reconciliation retains existing
containers. The explicit upgrade command replaces a controller after a confirmed
stop. An uncertain stop requires operator inspection. Stopping the manager leaves controllers alive; dashboard
Stop requests a confirmed native stop.

The mode-0600 manager JSON supplies `image` (Docker sha256 image ID), `prefix`,
`network`, `postgres_container`, and `service`. The latter is ServiceConfig
without `conversation_id`: private PostgreSQL URL, `authority_id`, `root`,
`workspace`, `homes`, `helper`, `tmux`, `tmux_version` and machine
`server_origin`. For Codex, add only `native` and `native_digest` inside
`service`. Each controller leases its login from the server's versioned login
store (`/v1/supervisor/login`) and writes refreshes back with compare-and-swap.
The fleet manager has no Codex login file or shared login volume. Existing
controllers that mount `/login` require an explicit upgrade. For Claude, use
`claude` and `claude_subscription_dir` as described below.
The manager supplies the scope and copies protected configuration through stdin
before startup.
Native processes use UID 10001. Lifecycle, admission and database material
remain root-only.

The controller checks the configured image and executable digests. Install the complete pinned Codex package: codex, adjacent codex-code-mode-host, codex-path/rg and codex-resources/bwrap. Verify all four against the matching aq-worker native-runtime pins. The CLI alone can answer text but cannot execute tools. This local
subscription adapter does not claim a new native mapper/resource qualification
or hostile-network containment. The development stack network is trusted.

### Install Claude in the fleet

Build the supervisor host with the same command registry features as the server.
For a mixed fleet, install the qualified Codex closure in the base image at
the paths already used by the fleet. Use the SHA-256 of the trusted Claude Code 2.1.318 Linux native
executable for the deployment architecture. Create a build context containing
only that executable, named `claude`. Supply the digest-pinned supervisor base
image and the Claude executable digest to the overlay.

```sh
docker build --file Dockerfile.supervisor-fleet \
  --build-arg SUPERVISOR_BASE_IMAGE="$SUPERVISOR_BASE_IMAGE" \
  --build-arg CLAUDE_NATIVE_SHA256="$CLAUDE_NATIVE_SHA256" \
  --tag "$FLEET_IMAGE_TAG" "$CLAUDE_BUILD_CONTEXT"
docker image inspect --format '{{.Id}}' "$FLEET_IMAGE_TAG"
```

Set the manager's `image` to that Docker image ID. The manager writes the image
ID into the controller config for new containers. Set `claude_subscription_dir`
in the manager JSON to the canonical absolute path of a root-owned mode-0700
directory on the Docker host, inaccessible to untrusted host users. Put the
owner's single-line `claude setup-token` value in a root-owned mode-0600 file
named `token` under that directory. Run the manager with access to this file.
Set these fields within the manager's `service` object.

```json
{
  "claude": {
    "native": "/opt/claude/claude",
    "native_digest": "<verified lowercase SHA-256 of claude>",
    "secret_file": "/claude-login/token"
  }
}
```

The fleet manager mounts the directory read-only. The controller reads the
token for Claude sessions and delivers it through the child environment. For
rotation, atomically replace `token` inside the same directory, retaining
ownership and mode. The controller resumes Claude with the new token at the
next idle point. Codex uses the versioned login lease described above.
A Codex-only installation can omit both Claude fields. A Claude-only installation
omits `native` and `native_digest` from `service`.

To verify the CLI and tool broker before rollout, run the pinned native binary
against the loopback qualification fixture. This uses synthetic credentials and
checks discovery, a task creation receipt and the final reply.

```sh
python3 scripts/claude-supervisor-cli-smoke.py "$CLAUDE_BINARY" --host-binary "$SUPERVISOR_BINARY"
```

### Upgrade an existing conversation

Keep the scope disabled during the upgrade. In the dashboard, stop the
supervisor and wait for its confirmed Stopped report. If the report says
Uncertain, resolve the retained session before upgrading. Update the mode-0600
manager config and restart its reconciliation service with the new config.
Run the upgrade for the conversation's UUID on the fleet host.

```sh
scripts/supervisor-service-manager.py "$PRIVATE_CONFIG" upgrade "$CONVERSATION_UUID"
```

The upgrade waits for a clean controller exit and parks the old container under
a name ending in `-upgrade-backup`. It reuses the named state and workspace
volumes. The replacement starts with the scope
disabled and must publish its own Stopped report before the manager removes the
parked container. Once the command succeeds, select the saved profile and
start the scope. Repeat for the other conversations individually.

If the upgrade is interrupted, leave the scope disabled and rerun the command
with the same config. A failed replacement that already exited requires operator
inspection. Check the scope label and the replacement's error in the retained
state directory, then remove only the exited replacement container with plain
`docker rm` and retry. Preserve the parked container and the named volumes
throughout recovery.

### Claude repository access

With both `supervisor_full_access` and `delivery_playbook` enabled, Claude can
use `repo_sync` to fetch the latest trees of `main` and AQ task branches for an
authorized project. Run it again to refresh the trees. In the same turn,
`repo_read` lists a directory or reads one tracked UTF-8 file. Use an empty path
to list the root, and choose `main` (the default) or `aq/<task-id>` as the ref.

Each `repo_sync` first syncs the project's `refs/heads/main` from its remote
into aq-git (`repo.retain_ref`, recorded like the main sync loop's), so a sync
after AQ publishes to `main` reads the published tree without an owner
`repo.sync`. Concurrent syncs of one repository share that refresh, and pack
requests and `repo_read` reach no remote. If the sync cannot complete (aq-git or
the remote is unavailable, or aq-git's operation socket is not configured),
`repo_sync` fails with a `remote:` message that says so, instead of serving a
`main` that may be stale.

A Git subprocess has up to 60 seconds. The broker limits file reads and raw
directory listings to 128 KiB, individual Git pack files to 128 MiB, and a
session's repository storage to 256 MiB. Each broker can sync up to 32 projects.
The host removes these shallow repositories from the session's private home once
the session is confirmed stopped.

Tools expose current scoped reads, task creation, task editing, priority and
dependencies. Project supervisors can only discover, read and mutate their own
project; the global supervisor has access to every AQ command. Tools check
the current owner identity, enabled control, session credential and scope.
The owner bridge admits a project supervisor's request only when it names that
project (a `/projects/{id}/` path segment, `payload.project_id` or a project
subject), or a resource the bridge maps to it (for example `attempt.cancel` and
`attempt.abandon` on an attempt launched in it). A read whose path names only
a task does neither, so it is refused with `403 manual_session_refused`
("Project supervisor can act only on its own project").
`task.route.history` (`GET /api/tasks/{id}/routes`) is such a read: project
supervisors cannot use it, while the owner and the global supervisor can. A
project supervisor sees a task's current route in the `routing` object of
`task.work` (with `prefer_harnesses` and `prefer_providers`) instead.
Discover schemas with
`aq-supervisor-host tool commands [NAME]`; invoke NAME with one CommandRequest
JSON on stdin. Files attached to an owner message are read with
`aq-supervisor-host tool attachment-text ID` (the attachment ID returned by
the mailbox read). It returns the extracted text, or `text: null` with an
explicit state and message. Only files of messages received by that
supervisor can be read (see `protocol/human-supervisor-conversation/v1`). Exact mutation
identities and receipts are retained across uncertain responses.

## Cutover and rollback

Deploy the server and supervisor images from the same source and feature set:
the supervisor binary embeds the command registry. Persistent sessions are the
default in both release images.

1. Review the owner's completed qualification record and actions log.
2. Disable every supervisor with `supervisor.control enabled=false` and wait for
   `stopped` with proof.
3. Take and verify a database backup before migration 0208 runs.
4. Deploy the matching server and supervisor image pair together. Migration
   0208 preserves mailbox conversations and converts retained replies (including
   attachments and cursor order) to posts, then drops bounded-turn state.
5. Upgrade fleet containers and re-enable supervisors. Each starts a fresh
   session pointing at its inbox, including mail received while stopped.

Rollback requires the previous image pair and a database restored from the
pre-cutover backup. Mail received after the backup is lost on rollback; record
that loss window in the cutover record. There is no compatibility path.

Deployment, qualification, backups, and production cutover are operator actions;
this source change does not perform them.

## Enable GitHub CLI access

The supervisor image includes a `gh` proxy on PATH. Access defaults to off.
The owner installs a named credential profile, then selects that name in the
`supervisor-limits` Settings group. No credential is supplied by AQ itself.

On the fleet host, provision a canonical root-owned mode-0700 directory with
one root-owned mode-0600 file per profile (single-line token, at most 4096
bytes). Keep it outside workspaces and native homes. Add the directory to the
private manager configuration as `github_profiles_dir`, and the profile paths
to its `service` object, for example:

```json
{
  "github_profiles_dir": "/secure/supervisor-github",
  "service": {
    "github_profiles": {
      "owner-github": "/github-profiles/owner-github"
    }
  }
}
```

These fields supplement the existing manager/service configuration. The manager
mounts that directory read-only at `/github-profiles`; it copies only profile
names and paths, never token bytes. Upgrade existing containers using the
procedure above to install the new image and mount. For a directly managed
container, mount the protected files yourself and configure `github_profiles`
in ServiceConfig.

Read `GET /api/settings/supervisor-limits` as the owner. Save through the same
owner Settings endpoint with `PUT`, using the returned revision and a fresh
operation UUID:

```json
{
  "limits": {"github_profile": "owner-github", "github_projects_enabled": false},
  "expected_revision": "<revision returned by GET>",
  "operation_id": "<fresh UUID>"
}
```

Only the global supervisor receives access by default. The independent
`github_projects_enabled` switch opts project supervisors into the selected
profile too; leave it false unless intended. Set `github_profile` to null to
disable access. Settings and scope are checked on every invocation, so changing
them affects the next command; it does not interrupt a running command. Rotate
a token by atomically replacing its file with the same ownership and mode.

Ensure the fleet network (or its configured `egress_network`) can reach
GitHub over HTTPS. Ask the global supervisor to run `gh auth status` and
`gh repo view OWNER/REPOSITORY`. Always name the repository explicitly: the
proxy runs outside the workspace, under a separate UID. It supports `api`,
`repo`, `pr`, `issue`, `run`, `workflow`, `release`, `search`, `status`,
`ruleset`, and `auth status`. Credential management, aliases and extensions are
unavailable. The actual binary and credentials are inaccessible to the native
agent. Only the GitHub subprocess receives `GH_TOKEN`, in memory; output is
captured and redacted before it reaches the agent or terminal. A private
temporary configuration directory is removed after each invocation, and no
GitHub login is written into the workspace.

The supervisor action log records `command: gh`, redacted `target.argv` and
`target.exit_code`, including denied invocations. An interrupted invocation
retains its audit intent with a null exit code. Execution is refused if the
initial audit write fails. Output is limited to 4 MiB per stream. Use normal
GitHub token permissions appropriate to the operations the owner authorizes;
this mechanism neither grants permissions nor creates a credential.
