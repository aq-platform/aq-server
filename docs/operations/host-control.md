# `server.restart` and `server.deploy`

Examples use default deployment names. For an existing installation, preserve
its configured units, Compose project, images and state paths; see
[existing host configuration](deployment-name-audit.md#existing-host-configuration).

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
Settings, and the open and last operation. For the owner each operation is the
whole row, with its `reason` and `detail`; a viewer sees it without the
reason, requester or detail. `GET /api/server/operations` lists the audit log.

Each operation has `progress`: the phases the host has started, oldest first,
as `[{"phase": "build", "at_ms": ...}, ...]`. A deploy goes `build`,
`migrate`, `activate`, `health`, and after a failure `rollback`, `health`; a
restart goes `restart`, `health`. The host writes them to
`<spool>/progress/<operation_id>.json` as each starts, and the server copies
them to the open operation every few seconds, so an operation that stays
`requested` for a long time shows the step it is in.

`server.deployment` (`/v1/agent/server/deployment`) is the same block as a
viewer sees it, for any task agent and with no grant: the deployed commit,
`source_revision`, and the open and last operation's state, typed error and
progress. It never shows a reason or detail.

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
| `repeated_failure` | 409 | the command failed the same way `repair_failure_count` times and its fix task has not landed; the message names the task |
| `invalid_commit` | 400 | not a full 40-digit lowercase commit |
| `not_on_main` | 403 | the commit is outside the history of the freshly fetched branch (default `origin/main`) |
| `fetch_failed` | 503 | Git could not refresh the deploy branch from `origin` |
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
| `failed` | `activation_failed`, `health_check_failed` | a step failed; after a deploy rollback the target may still be healthy (see detail); also used for restart failures or a receipt naming another commit |
| `failed` | `rollback_failed` | neither the previous nor target release passed readiness after rollback: **the host needs the owner** |
| `rolled_back` | `health_check_failed` or `activation_failed` | the new build was not healthy in time; the previous build runs again |
| `timed_out` | `host_timeout` | no receipt before the deadline (the host is down or stuck); an unclaimed request is withdrawn |

On every outcome the server sends the global supervisor a notice to relay in
the owner chat.

If the activation adapter exits unsuccessfully after switching the server,
host control probes readiness for the exact target revision. A healthy target
makes activation succeed, including re-entry that hits the adapter's old-image
guard. A recorded supervisor rollout failure still fails activation even when
the server is healthy. After rollback, readiness is checked even if the
rollback command exits unsuccessfully; command exit status alone does not
establish which release is healthy. The server settles from this host receipt.

The receipt says what host-control's own steps did. If the requested commit
still boots live after a `failed`, `rolled_back` or `timed_out` outcome, the
server corrects the record. This happens when the server booted after the
request and runs that commit. Another path on the host can start the commit,
for example the `aq-deploy.timer` that follows `:main`
([automated-deploy.md](automated-deploy.md)). The booted server records the
newest deploy as `succeeded` with its own boot as `settled_boot_id`. The
detail keeps what the host reported, and the owner is told again. Operation
`8a30c0f0` showed this: `release.py` exited 1 and the host reported
`build_failed`. Then dbe3bb98 booted about 22 s later while the old boot
`e311c8dc` stayed the `settled_boot_id`. Such a correction means two deployers
are active on the host. Disable the timer where host-control deploys.

## Host setup

1. **Server file.** Add the section and restart the server once by hand:

   ```toml
   [host_control]
   spool_dir  = "/var/lib/aq/host-control"   # absolute; the server writes requests/, reads receipts/
   repository = "/srv/aq/aq-server.git"      # a checkout the server can fetch into
   # main_ref = "origin/main"                # default
   ```

   In a container, mount the spool at `spool_dir` and a writable Git checkout
   or bare mirror at `repository`. Configure `origin` to point to the forge.
   The server fetches the branch named by `main_ref` before each ancestry
   check, even when an older config file sets `fetch = false`.

2. **Host file** for `aq-host-control` (see `deploy/host-control.example.toml`).
   Each command is an argument vector, run without a shell, with
   `AQ_HOST_OPERATION_ID`, `AQ_HOST_KIND`, `AQ_HOST_COMMIT`,
   `AQ_HOST_PREVIOUS_COMMIT` (empty when unknown) and `AQ_HOST_STEP` (the
   step, or for `logs` the step that failed) in its environment:

   | Command | Must |
   | --- | --- |
   | `build` | build or fetch `AQ_HOST_COMMIT` (built with `AQ_SOURCE_REVISION` set to it, so `/readyz` reports it); leave the running build alone |
   | `migrate` | optional; run migrations for the commit. Omit it when the server migrates at boot |
   | `activate` | make `AQ_HOST_COMMIT` the build the service runs and restart the service; return only after the old process stopped |
   | `restart` | restart the service on the build it runs; return only after the old process stopped |
   | `rollback` | make `AQ_HOST_PREVIOUS_COMMIT` (or the build before the last activation) the running build and restart |
   | `refresh` | optional, with `scripts_dir`; after a healthy deploy, put that release's scripts at `scripts_dir/<AQ_HOST_COMMIT>` (see [Release scripts](#release-scripts)) |
   | `logs` | optional; print what the host knows about the failed `AQ_HOST_STEP`: for `activate`, the result of any probe the step ran and the tail of the log it keeps; for `health`, the tail of the server's own log. It runs after a step fails and after a failed health check, before the rollback |

   When a command fails or runs past `command_timeout_secs`, the receipt's
   `detail` (and so the operation, the owner notice and the server log) says
   which step, the command line, the exit code or signal, and the last lines
   of its stderr and stdout. Values of the host-control process's credential
   variables (names containing `token`, `secret`, `password`, `database_url`
   and the like), credential assignments, URL passwords, bearer tokens,
   provider keys and private key blocks are replaced by `[redacted]`, and the
   whole is at most 2048 bytes. `aq-host-control` logs the same text. It can
   show what the command writes to its own stdout and stderr. A command
   that wrote nothing is reported as `... wrote nothing to stdout or stderr`.
   So a `build` wrapper that keeps a log file should also `tee` it to its
   output, print a line naming each stage before it runs (for example
   `stage: pull release`, `stage: docker build`, `stage: migration check`,
   `stage: image tag`), and print why it exits non-zero.

   **Private release build logs.** If the build adapter prints only
   `Private host build diagnostics: operations/<operation>/release-build.log`,
   set `build_log` in the host file to that log's absolute path, for example:

   ```toml
   build_log = "/var/lib/aq/host-control/operations/{operation_id}/release-build.log"
   ```

   Use the installed adapter's actual operations directory. The host replaces
   `{operation_id}` with the request UUID; it never follows a path printed by
   a command. After a failed `build`, it reads at most the final 64 KiB of a
   log modified during that step (with one second of filesystem clock slack).
   Missing, unreadable and stale logs leave the command diagnostics intact.
   The log is redacted by the same rules, then limited to 40 lines and 8192
   bytes before inclusion under `host logs`; the whole receipt detail still
   fits in 2048 bytes, so fewer lines may fit. Keep step names and the final
   error at the end of the adapter's log. The running release is untouched.
   No server receipt schema update is required.

   **A rollout script must put its failing probe and log tail in the
   receipt.** A step that sends a sub-command's output to a file (a supervisor
   rollout writing `fleet-activation.log`) leaves only its own exit in the
   tails above. Either print the probe result and the last lines of that log
   to stderr before exiting non-zero, or configure `logs` to print them. The
   `logs` output is redacted the same way, kept after the stderr and stdout
   tails under `--- host logs (last lines) ---`, and given up to half of the
   2048 bytes.

   A failed health check's detail names what was expected, the last probe
   (`GET <health_url>:` and the connection error, or the HTTP status and the
   `database` and `source_revision` it answered), then the `logs` output for
   `health`.

   **Supervisor rollout failures.** When `activate` also rolls the
   supervisor fleet, set `supervisor_rollout_log` in the host file to the log
   that rollout writes, with `{operation_id}` where the path has the request
   UUID (`/var/lib/aq/host-control/operations/{operation_id}/activation.log`
   for the repository's scripts). When a step
   fails and that file was written while the step ran, `aq-host-control`
   keeps, in the receipt's `rollout` member:

   - `probe`: the failing `prove_delivery` probe (for example
     `cursor_advanced` or `fresh_command`), and `scope` and `canary` when
     known;
   - `log_tail`: the last 50 lines of the log, at most 4096 bytes, redacted
     as above.

   The detail's first line then names the probe (`activate: supervisor
   rollout failed: prove_delivery probe fresh_command (canary codex-canary)
   failed`) above the generic text, such as `Supervisor rollout exited 1`.
   When no probe can be identified, the detail keeps the generic text and
   `rollout` keeps only the tail. Without the key, a probe is still read from
   the command's own stdout and stderr. The operation (`rollout` in
   `server.operations`), `server.status` (`control.last_operation.rollout`)
   and the owner notice show both. A viewer's `server.status` and the agent
   command `server.deployment` show the probe, scope and canary but not the
   log tail.

   The probe comes from this contract, which the rollout script should
   follow: as its last line on failure, to the log or to stderr, print

   ```text
   aq-rollout-failure: {"probe":"fresh_command","scope":"fleet","canary":"codex-canary"}
   ```

   `probe` is required; `scope` and `canary` are optional; other members are
   ignored. Each value must be a plain name (ASCII letters, digits and
   `_ . - : / @`; at most 64 bytes for `probe`, 128 for the others), and a
   value that looks like a credential is dropped. Without that line, the
   newest log line that names `prove_delivery` and a failure (`fail`,
   `error`, `timed out`, ...) is read, such as `prove_delivery fresh_command:
   FAIL canary=codex-canary` or `prove_delivery probe=cursor_advanced failed
   (scope=global)`.

   `scripts/roll.py` prints this line.

   `health_url` is the server's loopback `/readyz` as the host reaches it. The
   host waits for `database: ok` and, for a deploy, `source_revision` equal to
   the commit (after a rollback, to the previous commit when known).
   A failed health check within the request's `health_timeout_secs` triggers
   `rollback`.

3. **Run it** as a service next to the server (systemd example:
   `deploy/systemd/aq-host-control.service`): `aq-host-control --config
   /etc/aq/host-control.toml`. `--once` handles the waiting requests and exits.
   `--check` reads the host file and exits. Build it with
   `cargo build --release -p aq-host-control`, or take it from the server image
   ([Release scripts](#release-scripts)).

If the host stops between claiming a request and writing its receipt, the next
start writes a failed receipt for it rather than running it again.

## Release scripts

`scripts/release.py` is the host's side of a deploy for a Compose server with
a supervisor fleet. It runs `scripts/roll.py` for the fleet. Every path and
name comes from one file, `deploy/release.example.toml`. The server image
carries the scripts, their siblings, `scripts/worker-rollout.py` (the
`worker_update` command, [below](#published-image-deployment-and-worker-rollouts))
and `aq-host-control` in `/usr/share/agent-q/host-control`.

| Step | What `release.py` does |
| --- | --- |
| `build` | Checks that the commit is on main with successful `ci` and `server-image` push runs. Pulls the server image, verifies the published pair, composes the fleet image from the published base and the installed fleet's native tools, and writes the fleet manager's next configuration. The live release is untouched |
| `activate` | Dumps the database, recreates the central aq-git when the release pins another build of it (below), recreates the server, then upgrades the supervisors one at a time behind a canary. The fleet manager's configuration, its recorded server image included, is replaced after the canary passes |
| `rollback` | Restores the previous server, the previous aq-git image if `activate` replaced it, and the fleet. If a migration ran, it also restores the dump, unless attempts were recorded since |
| `restart` | Recreates the server on the image it runs |
| `refresh` | Copies the live release's scripts and daemon to `scripts_dir/<commit>` and runs that copy's `check` |

The expected feature set is the server image's `io.agent-q.supervisor-features`
label. The release receipt, the supervisor base and the fleet image must carry
the same one. No script names a feature.

The canary must be `running` before its upgrade and prove itself after it.
Another supervisor that is not `running` (`crashlooping`, say) is upgraded all
the same and not verified, so that it cannot block the deploy that may repair
it. The activation log says so in an `aq-rollout-note:` line and the
installation's supervisors get the same text as a message.

A fleet manager whose recorded server differs from the live one does not
refuse a deploy. The deploy rolls both, so they agree again. A deploy of the
commit that already runs does the same.

**Which copy runs.** `scripts_dir` holds one directory per release and two
links. The host file's commands and the service's `ExecStart` go through
`current`. No link moves while an operation is open, so a deploy and its
rollback run with the copy that was live before it. When the receipt is on
disk:

- after a success, the copy that carried the deploy out becomes `fallback`,
  and the new release's copy becomes `current`;
- after a failure, the two change places. A copy with broken scripts costs
  one deploy, and the fix ships with the other copy.

A `rollback` command that fails is run once more through `fallback`, the copy
that last carried a deploy out, when there is one.

A copy becomes `current` only if its `aq-host-control --check` passes with this
host's file. The daemon then replaces itself with the current copy's, keeping
its process ID. A copy that cannot be fetched leaves the links as they are, and
the operation's `detail` says why.

**The central aq-git.** The Compose service `aq-git` of the server's project
runs the server image, which carries the aq-git build that
`vendor/git-candidate.json` pins (`/usr/share/agent-q/git-candidate.json` in
the image). `activate` compares that file in the release's image with the one
in the image aq-git runs. When they are equal aq-git is left alone. When they
differ, or the running image has none, it writes the release's image into the
`aq-git` service's `image:` line of `compose_override`, which must have one,
and recreates only that service, before the server. It then requires that the
container's `/usr/local/bin/aq-git` is the build the image attests
(`aq-git-build.json`): a host mount that replaces the binary fails the deploy
instead of passing as refreshed. The refreshed aq-git must also still list the
credential profiles that the old one listed, or it could not reach a remote. An
installation that keeps them in a mounted file names it in
`AQ_GIT_CREDENTIAL_PROFILES` (`scripts/dev-git-supervisor.sh`), not in a wrapper
mounted over the binary. `rollback` puts the line and the container
back, after the server. While aq-git restarts, an agent's fetch or push is
refused with 503. The same clone and grant work again once it serves
(`native_offers::git_grant::a_node_fetches_and_pushes_again_after_aq_git_restarts`).
A restarted aq-git is on its default admission limits until the server hands
it `global.git_admission_limits` again, within a minute.

**Logs.** `operations/<operation>/release-build.log` holds the build.
`scripts/log-build.py` prints its redacted end for the receipt.
`operations/<operation>/activation.log` holds the server switch, the fleet
rollout and the rollback. `supervisor_rollout_log` keeps its end in
`server_operations.rollout`.

**Host file.** With the scripts, `host.toml` is (TOML expands no variables, so
write absolute paths):

```toml
scripts_dir = "/var/lib/aq/host-control/scripts"
supervisor_rollout_log = "/var/lib/aq/host-control/operations/{operation_id}/activation.log"
build    = ["/usr/bin/python3", "/var/lib/aq/host-control/scripts/current/log-build.py", "--log-dir", "/var/lib/aq/host-control/operations", "--", "/usr/bin/python3", "/var/lib/aq/host-control/scripts/current/release.py", "--config", "/etc/aq/release.toml", "build"]
activate = ["/usr/bin/python3", "/var/lib/aq/host-control/scripts/current/release.py", "--config", "/etc/aq/release.toml", "activate"]
restart  = ["/usr/bin/python3", "/var/lib/aq/host-control/scripts/current/release.py", "--config", "/etc/aq/release.toml", "restart"]
rollback = ["/usr/bin/python3", "/var/lib/aq/host-control/scripts/current/release.py", "--config", "/etc/aq/release.toml", "rollback"]
refresh  = ["/usr/bin/python3", "/var/lib/aq/host-control/scripts/current/release.py", "--config", "/etc/aq/release.toml", "refresh"]
worker_update = ["/usr/bin/python3", "-I", "/var/lib/aq/host-control/scripts/current/worker-rollout.py", "--deployer", "/srv/aq/ms1-worker-deploy.py"]
```

`worker_update` is needed only for [worker rollouts](#published-image-deployment-and-worker-rollouts).
A `logs` command (the server's `docker logs --tail 40`, say) is optional. It
runs after every failed step, a failed build included, and its output shares
the receipt's 2048 bytes with the step's own.

### First installation

Do this with no server operation open and with a server image that carries the
scripts already live. Later releases install themselves.

1. Write `release.toml` from the example.
2. Copy the release's scripts out of the live image:

   ```sh
   SCRIPTS=/var/lib/aq/host-control/scripts
   REV=$(docker inspect aq-server-1 --format '{{index .Config.Labels "org.opencontainers.image.revision"}}')
   install -d -m 0700 "$SCRIPTS"
   c=$(docker create --network none "$(docker inspect aq-server-1 --format '{{.Image}}')")
   docker cp "$c:/usr/share/agent-q/host-control" "$SCRIPTS/$REV"
   docker rm "$c"
   ln -s "$REV" "$SCRIPTS/current"
   python3 "$SCRIPTS/current/release.py" --config /etc/aq/release.toml check
   ```

3. Write the new host file beside the old one and check it with
   `"$SCRIPTS/current/aq-host-control" --config <new file> --check`. Then keep a
   copy of the old file and put the new one in its place.
4. Point the service's `ExecStart` at `$SCRIPTS/current/aq-host-control`, reload
   the service manager and restart the service.

To go back, restore the old host file and `ExecStart` and restart the service.

Tests: `python3 scripts/test-release.py`, `python3 scripts/test-log-build.py`
and `cargo test -p aq-host-control`.

## Logs (`server.logs`)

`server.logs` (`GET /api/server/logs?source=<name>&lines=<n>`) returns the last
lines of one log on the host. The owner and the global supervisor may call it.
Project supervisors may not, because a host log shows every project's work.
It changes nothing and has no Setting. Without `source` it lists the names.

`[server_logs.sources]` in the host file names the logs and the command that
reads each one ([example](../../deploy/host-control.example.toml)). Callers send
a name and a line count, never a command. `max_lines` and `max_bytes` bound a
read; `0` means the default, 300 lines and 32768 bytes. `aq-host-control`
redacts credentials before it cuts the text and before the text leaves the host.

```sh
aq --json server logs
aq --json server logs --source worker-main --lines 100
```

A source that cannot be read (not configured, a stopped service manager, a
machine that is asleep, a command that runs longer than 8 s) answers
`available: false` with the `reason`. Each request is answered on its own, at
most four reads at once, so a source that hangs never holds up a listing or
another source. A listing also returns `unavailable`: the sources whose last
read failed, with the reason, or whose read has not ended. The command itself
fails only with `not_configured` (no `[host_control]`), `host_unavailable` (the
request cannot be written to the spool) or `host_timeout` (no answer from
`aq-host-control` in 11 s, within the route's 15 s request deadline). The
`host_timeout` message names the stage: host control did not take the request
(it is stopped or an older build) or took it and did not answer, and the
source. Logs are read beside the operations, so they answer while a deploy
runs.

Add `[server_logs]` only once both the `current` and `fallback` release copies
know it: an older `aq-host-control` refuses a host file with an unknown section.

## Watchdog

Every other repair runs through the server and the database.
`scripts/watchdog.py` needs neither. A systemd timer runs it each minute, and
each run does the following:

1. It stands aside while a host-control operation is open in the spool or
   another tool holds `server_lock`.
2. If free space is under `min_free_gib`, it removes the oldest deploy dumps
   beyond the newest `keep_dumps`, then runs `free_commands`, until there is room.
3. It checks PostgreSQL, then `/readyz`, then the age of the oldest unprocessed
   event. The first that fails `failures_before_restart` times in a row is
   restarted, at most `max_restarts` times in `restart_window_secs`. A database
   that is still recovering is not interrupted. Stalled events restart the
   server once; if that does not help, the owner is told.

Every action and its reason goes to the journal. The owner is told of each
restart, clean-up, recovery and bound reached through the Discord webhook in
`webhook_file`; a notice that cannot be sent is tried again on the next run.
The [example](../../deploy/watchdog.example.toml) documents each value. `0`
switches a policy line off.

It ships with the release scripts. To install it, write `/etc/aq/watchdog.toml`,
copy `aq-watchdog.service` and `aq-watchdog.timer` from `deploy/systemd` to
`~/.config/systemd/user`, correct the paths in the service, run
`watchdog.py --config /etc/aq/watchdog.toml --check`, then
`systemctl --user enable --now aq-watchdog.timer`. Stop the timer before you
stop the stack on purpose. An installation on `scripts/deploy.py` has another
deploy lock: the spool is then the only sign of an open deploy.

Tests: `python3 scripts/test-watchdog.py`.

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
| `production_features` | `workflow` (`.github/workflows/server-image.yml`), `commit` and `features`: the candidate's `CARGO_FEATURES`; `deployed_commit` and `deployed_features`: the same for `rollout.deployed_commit`; `changed`: `true` or `false`, or `null` when either string could not be read (then `error` may hold the typed GitHub error). Read with `GET /contents` at each commit |
| `warnings[]` | advisory, never part of `ready_to_deploy`: `production_features_changed` (the candidate's feature string differs from the deployed one, see [Production feature string](#production-feature-string)), `production_features_unknown` (the comparison could not be made; check by hand) |

`production_features_changed` needs a host step first only on a host that still
runs its own release adapter instead of the [release scripts](#release-scripts).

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

## Production feature string

Production builds use one compile-time feature string, the `CARGO_FEATURES`
env entry in `.github/workflows/server-image.yml`. It is currently:

```
project_environments,supervisor_full_access,provider_records,scoped_playbooks
```

The release receipt and both image labels (`io.agent-q.supervisor-features`)
carry it, and `release.py` reads it from the image, so a changed string needs
no host step. `supervisor_full_access` gates no code. It can go once every host
runs the repository's scripts; see
[Compatibility feature label](automated-deploy.md#compatibility-feature-label).

The repository keeps the same string as `PRODUCTION_FEATURES` in
`scripts/release-pair.py`. The CI lint job runs
`python3 -I scripts/release-pair.py check-workflow`, which fails while the
workflow and the constant differ. `server.release_checks` reports
`production_features_changed` for a candidate with another string.

## Related

[Global supervisor host execution](host-exec.md) documents the separate
owner-enabled shell service and its kill switch.

`docs/operations/automated-deploy.md` describes the aq timer that
deploys `:main` images; use `aq-host-control` instead of, not alongside, such a
timer, or the two will fight over which build runs.

## Published image deployment and worker rollouts

For a Compose installation that deploys with `scripts/deploy.py`, configure the
host daemon's `image_deploy` command as shown in
[the host configuration](../../deploy/host-control.example.toml). It takes the
place of `build`, `migrate`, `activate`, `rollback` and `restart`, so a host on
the [release scripts](#release-scripts) leaves it out.
It runs the installed `deploy.py apply --host-request` when `server.deploy`
receives a commit on main. The script selects `sha-<commit>` in the configured
server image repository, checks the source revision label, and pins the pulled
digest before changing the stack. It records and verifies a database backup,
checks the running release and its worker listener, and restores the preceding
server image and database state on failed verification. The AQ operation stays
open until the host reports an outcome. A separate `server.restart` request is
refused while a deployment is open. After an interruption, the restart path
takes the same host lock and refuses to restart while the deployment journal
still records an unfinished switch. A new `server.deploy` request reconciles
that journal before it can start another deployment.

`worker-rollout.py` ships with each release like the
[release scripts](#release-scripts): point `worker_update` at
`scripts_dir/current/worker-rollout.py`. A host without `scripts_dir` copies it
from the server image's `/usr/share/agent-q/host-control`. Install the existing
`ms1-worker-deploy.py` on the host; it comes from the worker's repository.
Set the host daemon's `worker_update` command and the server's
`host_control.worker_rollout_enabled = true`. Both deployment commands use
the owner-controlled `server_deploy_enabled` Setting. Disable the automatic
server and worker image timers on this installation so they cannot advance
a release before the AQ rollout verifies it.

The owner or global supervisor starts the worker rollout with
`worker.rollout.start` and supplies the full published worker revision,
`canary_node_id`, `operation_id` and a reason. Reuse the operation ID on a
retry. The node must be on a registered machine accepting work and equipped
with a hosted update receiver. The playbook takes a fleet snapshot of
registered, non-stopped machines and requires an update receiver on each
machine still running an older revision. A worker
release must have a published image for both the target and the currently
installed revision. The host extracts the worker binary from the image and
checks its reported version before staging the receiver installer.

The playbook runs the canary first. The canary receives runnable work through
its usual scheduling route during verification. AQ checks the canary
node's registered revision, a fresh authenticated start receipt for an
attempt offered on that revision, and that attempt's recorded successful result.
`worker.rollout.show` takes the same operation ID and returns the canary proof
with the result and attempt IDs and timestamps. The playbook then updates the
remaining machines one at a time. Each host step and the proof window use
`server_control_timeout_ms`; failed or missing verification triggers a
compensating receiver update to each affected machine's own prior revision.
An idle canary with no new result before the deadline also rolls back.
Inspect `worker.rollout.show` for the outcome of every update and rollback.

A new build that holds slots is rolled back before it reaches the next
machine. AQ records each node's count of held slots (the worker's slot
availability report, without slots that are finishing an attempt, which every
healthy build reports) before its machine is updated. After the update, a node
that reports more held slots than the supervisor Setting
`worker_rollout_held_slots` (default 1), and more than it had before, ends the
rollout with `error` `new_build_held_slots` and the compensating updates. The
rollback is a host request to the update receiver, so it needs no free slot.
Set the Setting to 0 to switch the check off; it is read on every tick, so a
change applies to an open rollout. The last machine is judged only until its
update is confirmed.

While a rollout is open, one node of the last machine still to be updated
keeps `worker_rollout_repair_slots` idle slots (default 1) for recovery repair
tasks, so the fix for a bad build has a slot on the previous build. Other
tasks are not offered those slots, and the poll records
`worker_rollout_repair_reserve`. The reserve ends when the last machine's
update begins or the rollout finishes. A fleet of one machine has no node on
the previous build and no reserve. 0 keeps no slot.

### Recovery repair tasks

Set `supervisor.repair_project` to the AQ project that should own recovery
repairs. Set `supervisor.repair_workspace_projects` to the AQ sibling projects
the repair agent needs to write. Each source workspace must have a
preauthorized write policy for the repair project. AQ reserves one open
repair task per signature and attaches later observations to it. The failure
count, lookback, and no-progress threshold come from `repair_failure_count`,
`repair_failure_window_ms`, and `repair_no_progress_ms` in supervisor Settings.
`repair_failure_count` 0 switches repeated-failure repairs and their stops off.

The sources are slot recovery incidents, task holds that make no progress,
launches that fail before the agent's first turn, and failed `server.deploy`
and `server.restart` operations. A launch failure's signature is the worker's
error. A failed server operation has a machine-readable signature only when a
rollout probe failed; otherwise AQ derives one from the first error line of
the stored rollout log tail, or of the build log tail in the operation's
detail (the last line when no line says "error"), with IDs and digits removed.
Server operation failures count since the operation last succeeded, however
far apart; the other sources count inside the lookback.

While the repair of a server operation is open, the next request for that
operation is refused with `repeated_failure` and the fix task's ID. The stop
ends when the fix lands (its change merges or its completion is confirmed) or
the operation succeeds. After that the same failure counts from zero and can
be filed again. The owner overrides a stop by setting `repair_failure_count`
to 0, which records a reason as every Settings write does.

After the fixed revision rolls out, `worker.slot.recover` queues a retained
reconciliation archive on its original node and slot. Pass the node ID, slot,
and archive ID from the repair evidence. The worker picks up the archive when
the slot is idle.

<<<<<<< HEAD
### Sealed playbooks

A sealed playbook can run `server.deploy`, `worker.rollout.start`,
`worker.slot.release`, `worker.slot.recover` and `owner.escalate` (host catalog
2.15.0) and react to `aq.recovery.failure_signature` and
`aq.recovery.no_progress`. Each command needs its own owner Setting
(`playbook_*_enabled`, off by default) besides the checks above; see
[self-healing host commands](self-healing-host-commands.md).
=======
## Home disk and pre-deploy dump retention

The host daemon samples `[reclaim].home_volume` (default `/home`) into
`status/home-disk.json` in its shared spool. AQ reports it as `central home`
next to the Docker disk (`central`) in health checks and the supervisor digest.
`global.supervisor_limits.health_home_disk_free_bytes` is its independent
threshold (default 64 GiB; 0 disables the finding). The sample is taken on the
host so a container's `/home` cannot accidentally stand in for the host disk.
Samples older than two minutes are discarded on the next server reclaim tick.

When `global.supervisor_limits.reclaim_interval_ms > 0`, the host also prunes
pre-deploy dumps periodically, even when both disks have plenty of space.
`global.supervisor_limits.reclaim_predeploy_dumps_kept` defaults to **5** and
accepts 1–1000. The newest N dumps always survive. Dumps referenced by the
current and previous release survive in addition to that count. Configure the
host daemon with the same release configuration used by `release.py`:

```toml
[reclaim]
volume = "/var/lib/docker"
home_volume = "/home"
predeploy_config = "/etc/aq/release.toml"
```

The release file supplies `backups_dir` (for example `/home/aq/deploy/backups`),
`state_dir`, `scripts_dir`, and `server_lock`. Only regular files named
`agent_q-before-<unix seconds>.dump` are candidates. The host takes the same
lock as `release.py`, reads the `current` and `fallback` script links and
protects backups named by their operation journals (including retries and
operations switching from those releases). Missing links, identical current
and fallback releases, or unreadable journals defer pruning and appear in the
reclaim receipt. A busy deploy also defers pruning. Keep those journals until
the corresponding release no longer needs its backup. Generic `dump_dirs`
reclaim excludes these pre-deploy files.

Without a low Docker disk, periodic retention does not prune images, build
folders or generic dumps. Their existing `health_disk_free_bytes`,
`reclaim_old_ms`, and `reclaim_dumps_kept` settings still apply. A
`reclaim_interval_ms` of 0 disables new server reclaim orders. The watchdog's
32 GiB floor remains an independent emergency backstop, unchanged.
>>>>>>> refs/remotes/central/main
