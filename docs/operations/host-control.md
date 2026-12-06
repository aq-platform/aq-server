# `server.restart` and `server.deploy`

The owner, and through the owner bridge the global supervisor, can restart the
AQ server and deploy a merged commit without the owner at the host. Both are
**off until the owner turns them on** in Settings, and both need a host program
that does the work: the server never touches systemd or Docker.

## How it works

```
owner / global supervisor ──server.restart / server.deploy──▶ aq-server
        aq-server: guards, audit row (server_operations), request file
                         │  <spool>/requests/<operation_id>.json
                         ▼
        aq-host-control (on the host): build, migrate, restart, health, rollback
                         │  <spool>/receipts/<operation_id>.json
                         ▼
        aq-server (the restarted one): reads the receipt, settles the operation,
        tells the global supervisor, which tells the owner in the owner chat
```

The server cannot wait for its own restart, so the operation is a row in
`server_operations` and **the first server that finds the receipt settles it**.
A restart drains in-flight requests (SIGTERM, the server's graceful shutdown).
Running worker attempts live on the workers, not in the server, so they keep
running and the workers reconnect; the new process re-reads what it reads at
startup, such as provider credentials.

`server.status` (`GET /api/status`) reports, under `control`: `boot_id` and
`booted_at_ms` (new after a restart), `deployed_commit`, `source_revision` (the
running build's own revision), whether `[host_control]` is configured, the two
Settings, and the open and last operation. `GET /api/server/operations` lists
the audit log.

## Settings (owner)

The `supervisor` limits group (`/api/settings/supervisor-limits`):

| Field | Default | Meaning |
| --- | --- | --- |
| `server_restart_enabled` | 0 | 1 lets `server.restart` run |
| `server_deploy_enabled` | 0 | 1 lets `server.deploy` run |
| `server_control_cooldown_ms` | 300000 | least time from one request to the next, whatever its outcome |
| `server_control_health_timeout_ms` | 120000 | how long the new server has to become healthy before the host rolls a deploy back |
| `server_control_timeout_ms` | 1800000 | the whole operation, including the build; after it the operation ends `host_timeout` |

## Guards

A command is refused (HTTP status, `error` in the body) when:

| `error` | Status | When |
| --- | --- | --- |
| `disabled` | 403 | the Setting for this command is 0 |
| `not_configured` | 503 | no `[host_control]` section (a deploy also needs `repository`) |
| `in_progress` | 409 | another restart or deploy has no outcome yet (one at a time, enforced by a unique index) |
| `cooling_down` | 409 | inside the cool-down; `retry_after_ms` says how long |
| `invalid_commit` | 400 | not a full 40-digit lowercase commit |
| `not_on_main` | 403 | not an ancestor of `main_ref` (default `origin/main`) in `repository` |
| `host_unavailable` | 503 | the spool is not writable |

Every call is a row in `server_operations`: who (`requested_by`, and
`requested_via` `owner` or `supervisor`), why (`reason`, required), when, the
outcome and the typed error. A refused call is a row too (state `refused`).
Through the command surface the call is also in the command audit log. A retry
with the same `operation_id` returns the first answer. The newest 1000 rows are
kept.

## Outcomes

An accepted request answers 202 with the operation. Its `state` becomes:

| `state` | `error` | Meaning |
| --- | --- | --- |
| `succeeded` | | done; for a deploy the new commit answers its health check |
| `failed` | `build_failed`, `migration_failed` | nothing changed: the old build still runs |
| `failed` | `activation_failed` | a restart step failed, or the receipt named another commit |
| `failed` | `rollback_failed` | the rollback did not restore a healthy server: **the host needs the owner** |
| `rolled_back` | `health_check_failed` or `activation_failed` | the new build was not healthy in time; the previous build runs again |
| `timed_out` | `host_timeout` | no receipt before the deadline (the host is down or stuck); an unclaimed request is withdrawn |

On every outcome the server sends the global supervisor a notice to relay in
the owner chat.

## Host setup

1. **Server file.** Add the section and restart the server once by hand:

   ```toml
   [host_control]
   spool_dir  = "/var/lib/aq/host-control"   # absolute; the server writes requests/, reads receipts/
   repository = "/srv/aq/aq-server.git"      # a checkout the server can read; for the main-ancestry check
   # main_ref = "origin/main"                # default
   # fetch    = true                         # git fetch origin before the check (default)
   ```

   In a container, mount `spool_dir` into the server and mount a git checkout
   (or a bare mirror kept fetched) at `repository`.

2. **Host file** for `aq-host-control` (see `deploy/host-control.example.toml`).
   Each command is an argument vector, run without a shell, with
   `AQ_HOST_OPERATION_ID`, `AQ_HOST_KIND`, `AQ_HOST_COMMIT` and
   `AQ_HOST_PREVIOUS_COMMIT` (empty when unknown) in its environment:

   | Command | Must |
   | --- | --- |
   | `build` | build or fetch `AQ_HOST_COMMIT` (built with `AQ_SOURCE_REVISION` set to it, so `/readyz` reports it); leave the running build alone |
   | `migrate` | optional; run migrations for the commit. Omit it when the server migrates at boot |
   | `activate` | make `AQ_HOST_COMMIT` the build the service runs and restart the service; return only after the old process stopped |
   | `restart` | restart the service on the build it runs; return only after the old process stopped |
   | `rollback` | make `AQ_HOST_PREVIOUS_COMMIT` (or the build before the last activation) the running build and restart |

   `health_url` is the server's loopback `/readyz` as the host reaches it. The
   host waits for `database: ok` and, for a deploy, `source_revision` equal to
   the commit (after a rollback, to the previous commit when known).
   A failed health check within the request's `health_timeout_secs` triggers
   `rollback`.

3. **Run it** as a service next to the server (systemd example:
   `deploy/systemd/aq-host-control.service`): `aq-host-control --config
   /etc/aq/host-control.toml`. `--once` handles the waiting requests and exits.
   Build it with `cargo build --release -p aq-host-control`.

If the host stops between claiming a request and writing its receipt, the next
start writes a failed receipt for it rather than running it again.

## Release checks before a deploy (`server.release_checks`)

`server.deploy` checks only that the commit is on `main`. Before asking for
one, the global supervisor (or the owner) reads
`server.release_checks` (`GET /api/server/release-checks/<commit>`) to see
whether that exact commit passed the protected AQ Server release builds. It
is read-only: it writes nothing, adds no deploy gate and leaves
`server.deploy` and its guards unchanged. Deploying stays owner-controlled
through the `server_deploy_enabled` Setting and `aq-host-control`.

The server reads GitHub with its own `[delivery.github]` App, using an
installation token limited to the one repository. It sends only `GET`
requests, and no token reaches the caller or the result. The supervisor needs
no GitHub profile, and the App gets no new write access.

The answer has:

| Field | Meaning |
| --- | --- |
| `repository`, `event` (`push`), `branch`, `commit` | what was checked |
| `branch_head` | the branch head when read |
| `checks[]` | one per required workflow file: `workflow`, `verdict`, and `run` (`id`, `run_attempt`, `name`, `path`, `event`, `head_branch`, `head_sha`, `status`, `conclusion`, `html_url`) of the newest qualifying run |
| `state` | `qualified`: every required run succeeded. `pending`: one has not finished or does not exist yet. Otherwise `failed` (a run failed, timed out or could not start), `cancelled` (cancelled while the commit is still the branch head) or `superseded` (cancelled after the branch moved on, or `stale`) |
| `ignored_runs[]` | runs on the commit that do not count, with a `reason`: `not_a_push` (pull request, merge queue, dispatch), `other_branch`, `other_commit`, `other_repository`, `not_required` |
| `rollout` | `deployed_commit`, `deploy_enabled`, `open_operation` and `last_operation`, as `server.status` shows them |
| `ready_to_deploy`, `not_ready[]` | `true` only when `state` is `qualified` and nothing blocks. Otherwise `not_ready` names the blockers: `checks_<state>`, `operation_in_progress`, `already_deployed`, `last_deploy_of_commit_failed`, `deploy_disabled` |

Refusals: `invalid_commit` (400), `not_configured` (503, no
`[host_control.release_checks]` or no `[delivery.github]`),
`github_unavailable` (502, with GitHub's typed `github_error`; for example
`github_status` with "Resource not accessible by integration" when the App
lacks `actions: read`).

### Operator configuration (still to install)

1. Add to the server file, next to `[host_control]`, and restart the server
   once:

   ```toml
   [host_control.release_checks]
   repository = "aq-platform/aq-server"
   # branch    = "main"                              # default
   # workflows = ["ci.yml", "server-image.yml"]      # default
   ```

2. The `[delivery.github]` App must have an installation for the repository's
   owner (`installations`), and the repository permissions **Actions: read**
   and **Contents: read** (Metadata is implied). Delivery already reads check
   runs and job logs with this App; check the App's settings if it was
   installed without Actions.

### Verifying it

As the owner (or the global supervisor through its owner bridge), take the
newest commit on `main`, then run:

```sh
sha=$(git ls-remote https://github.com/aq-platform/aq-server refs/heads/main | cut -f1)
aq --json server release-checks --commit "$sha"
# compare with GitHub's own record, read-only:
gh run list -R aq-platform/aq-server --commit "$sha" --json databaseId,workflowName,event,headBranch,status,conclusion
```

Expect `state: pending` while either workflow runs, then `qualified` with
the same run ids and `success` conclusions that `gh run list` shows for the
`push` event. A pull-request or merge-queue run on the same commit appears
only in `ignored_runs`. Before a deploy, `ready_to_deploy` must be `true`;
`rollout` shows what runs now and whether another deploy is in flight.

## Migrations and rollback

The server applies its migrations at boot (the `migrate` command is only for a
host that runs them apart). Migrations are additive, so the previous build
still reads a database a newer build migrated; if a particular deploy cannot
promise that, take a backup in `build` and restore it in `rollback`.

## Related

`docs/operations/ms1-automated-deploy.md` describes the aq-ms1 timer that
deploys `:main` images; use `aq-host-control` instead of, not alongside, such a
timer, or the two will fight over which build runs.
