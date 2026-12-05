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

## Migrations and rollback

The server applies its migrations at boot (the `migrate` command is only for a
host that runs them apart). Migrations are additive, so the previous build
still reads a database a newer build migrated; if a particular deploy cannot
promise that, take a backup in `build` and restore it in `rollback`.

## Related

`docs/operations/ms1-automated-deploy.md` describes the aq-ms1 timer that
deploys `:main` images; use `aq-host-control` instead of, not alongside, such a
timer, or the two will fight over which build runs.
