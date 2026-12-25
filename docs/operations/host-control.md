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
establish which release is healthy. The server settles from this host receipt,
so install the updated `aq-host-control` binary and restart its host service
to use these checks. The host-local `release.py` adapter is maintained separately.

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
   Install and restart the updated host daemon before adding this key; older
   daemons reject unknown configuration keys. A server image update alone
   does not install it. No server receipt schema update is required.

   The local regression
   `cargo test -p aq-host-control --locked --lib host::tests::a_private_release_build_log_reaches_the_failed_receipt_and_settlement`
   exercises a preparation wrapper that redirects output and prints only the
   private path. It proves receipt diagnostics and redaction, not the cause
   of operation `56357a18-2140-416b-8eec-112595f0b502`. Reproducing that build
   requires the installed host-owned `release.py`, its service environment
   and retained log, which are not repository inputs. Inspect those before
   changing release gates or claiming the build defect repaired. After the
   host repair, a separately approved deploy must confirm
   `server.status.deployed_commit` equals the qualified target commit.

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
   that rollout writes (for example the roll-supervisors log). When a step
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

   **Operator step.** The host's rollout tooling (`roll.py` /
   `fleet_roll`) is not in this repository. To get the probe reliably,
   update it to print the `aq-rollout-failure:` line above when a
   `prove_delivery` probe fails, set `supervisor_rollout_log` in the host
   file, and install and restart `aq-host-control` from this release. Deploy
   the server release first: an older server cannot read a receipt with a
   `rollout` member and settles that operation as `host_timeout`.

   `health_url` is the server's loopback `/readyz` as the host reaches it. The
   host waits for `database: ok` and, for a deploy, `source_revision` equal to
   the commit (after a rollback, to the previous commit when known).
   A failed health check within the request's `health_timeout_secs` triggers
   `rollback`.

3. **Run it** as a service next to the server (systemd example:
   `deploy/systemd/aq-host-control.service`): `aq-host-control --config
   /etc/aq/host-control.toml`. `--once` handles the waiting requests and exits.
   Build it with `cargo build --release -p aq-host-control`. Install the binary
   and restart the host-control service separately to pick up command-output
   capture changes. A build failure that shows only `exit status` can come
   from an older installed host-control binary.

If the host stops between claiming a request and writing its receipt, the next
start writes a failed receipt for it rather than running it again.

### Diagnosing `build: exit status: 1: ` with an empty tail

The four reported operations `be2c7732`, `31c3e61e`, `5b0e9a1c` and
`cb90de48` used this older diagnostic format. The current `CommandHost::run`
in `crates/aq-host-control/src/host.rs` uses `output::failure`, which names
the argv and exit code and explicitly explains silent output. `execute`
copies that error into the receipt; `settle::from_receipt` preserves it as
the deploy operation detail. Updating the server image alone does not update
the separately installed host daemon. The observed format is evidence of
an older daemon or a different host-side adapter, not evidence that the
current settlement path dropped the output.

`aq-host-build` is an operator-installed command, not a script shipped in
this repository. The empty historical detail cannot establish which build
stage failed. `AQ_HOST_COMMIT` is passed explicitly by the current daemon;
the command environment test exercises it. Server `/readyz` checks the
running server and database, and the combined database/driver check does not
execute the host build wrapper. Passing those checks or protected release
checks does not establish that the host can prepare a release.

The host operator must install the updated `aq-host-control` binary and
restart its service separately. Inspect the service's actual executable and
configured build argv, then inspect the retained build logs for these
operations. Make the build wrapper emit stage diagnostics and mirror any
private log to stdout/stderr with credentials omitted. Check its prerequisites
under the service's user and environment: the requested commit, release
access, build directory permissions and required tools. Any host-managed
combined readiness command must include that wrapper's non-mutating
prerequisite checks and fail when they fail. No such wrapper or combined
probe is available here to modify or verify. Do not infer the original
build failure's cause from a silent exit, or retry a deploy as a diagnostic;
the global supervisor owns deployment after merge.

## Install the repository build-log wrapper on the host

`scripts/log-build.py` runs a build argv without a shell, stores its combined
stdout/stderr in a private mode-0600 log, and on failure prints the last 40
nonempty lines (at most 8192 bytes) to stderr. The final lines name the stage,
command and exit code. Environment credential values, credential assignments,
provider keys, URL passwords, bearer tokens, JWTs, private key blocks and paths
under `HOME` are redacted from that summary. The private log is unredacted;
keep its directory private. Lines longer than 64 KiB are omitted from the
summary to avoid exposing fragments of credentials. Success is silent and
preserves the private log; nonzero child status is propagated.

The existing daemon captures this stderr in the deploy receipt. Its 2048-byte
detail limit means fewer than 40 lines can fit. Stage and command are printed
last so they survive suffix truncation. This does not change receipt schemas,
release qualification, activation or rollback.

The reported installation invokes a separate
`aq-latest-20261205/host-control-457/log-build.py` around
`deploy/host-control/release.py build`. Neither installed file is shipped in
this repository or updated by a server image deployment. The owner must:

1. Inspect the host service's `ExecStart` and configuration file (use
   `systemctl --user cat aq-host-control.service`, or `systemctl cat` for a
   system service). Preserve the existing service user, environment, release
   adapter and all other step commands. Back up the current configuration and
   wrapper. Use the qualified main checkout containing this change.
2. Install the wrapper beside the existing adapter, outside the numbered
   `host-control-457` directory. Use the adapter directory documented in
   [the release cache runbook](supervisor-release-cache.md) and
   [the supervisor base install instructions](supervisor-base.md#install-the-host-adapter-update):

   ```sh
   HC="$HOME/.local/share/aq/deploy/host-control"
   install -m 0644 scripts/log-build.py "$HC/log-build.py"
   ```

3. In the host service's TOML, replace only `build` with this argv, expanding
   the placeholder below to the **absolute** existing host path. TOML does
   not expand `$HOME` or `~`. Keep the actual existing operations directory
   if it differs from this example:

   ```toml
   build = ["/usr/bin/python3", "/ABSOLUTE-HOME/.local/share/aq/deploy/host-control/log-build.py", "--log-dir", "/ABSOLUTE-HOME/.local/share/aq/deploy/host-control/operations", "--", "/usr/bin/python3", "/ABSOLUTE-HOME/.local/share/aq/deploy/host-control/release.py", "build"]
   ```

   `--log-dir` uses the daemon's `AQ_HOST_OPERATION_ID` UUID to create
   `operations/<operation>/release-build.log`. Omit `build_log` when using
   this wrapper: stderr already includes the summary. This avoids splitting
   the receipt budget between duplicate tails. Retain other logging settings.
4. In the separately maintained `release.py`, before **each** nested step
   print `stage: <name>` and `command: <argv>` to the wrapper's captured
   stdout/stderr, with flushing enabled. Mirror the nested command's output
   to that stream, or print its final error lines there before propagating
   failure. For example:

   ```python
   print('stage: native overlay', flush=True)
   print('command: ' + shlex.join(argv), flush=True)
   subprocess.run(argv, check=True)  # inherits the wrapper's captured streams
   ```

   Import `shlex` in that adapter. Apply this to pull, image verification,
   native composition, state-format checks and tagging as applicable. If a
   nested command remains redirected to another private file, this wrapper
   cannot discover its errors or failing command. Without stage markers it
   reports `release build` and the top-level adapter argv; a new stage without
   a command explicitly reports `(not reported by adapter)`.
5. Restart the actual host-control service to reload the configured argv
   (`systemctl --user restart aq-host-control.service`, or its configured
   system equivalent). An older daemon with bare exit-status diagnostics
   also needs `cargo build --release --locked -p aq-host-control`, installation
   of that binary at its existing `ExecStart` path, and a service restart.
   No server deploy installs either the wrapper or daemon.

Before requesting any deploy, run the local wrapper and receipt regression
tests listed below, then under the host service user/environment exercise a
deliberately failing **fixture**, verifying that its stage and redacted errors
reach stderr. Do not run the real adapter as a fixture: it prepares releases.
A separately authorized deployment can verify real receipt diagnostics after
the host adapter instrumentation is installed. Do not redeploy merely to
discover the original failure.

For task `f1c3e5a7-9b2d-4f6e-8a0c-5d7b3e1f9a24`, current supplied main
`1c2999fd853adab165074bc8fee235b35c864dc2` contains no `release.py` build
adapter. The sandbox attempt
`python3 /aq/main/deploy/host-control/release.py build` exits 2 with
`No such file or directory`; Docker and `gh` are also absent. This is a missing
host input, not a reproduction of the production exit 1. Green protected
builds do not establish the host build failure's root cause. The installed
adapter and original private log are still needed to determine it; the
installation above repairs diagnostic visibility, not the unknown build
defect. The repository checks are:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-log-build.py
cargo test -p aq-host-control --locked --lib host::tests::repository_build_wrapper_keeps_stage_and_errors_in_the_receipt
```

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
| `warnings[]` | advisory, never part of `ready_to_deploy`: `production_features_changed` (the candidate's feature string differs from the deployed one, so the host adapter must be updated first, see [Production feature string](#production-feature-string)), `production_features_unknown` (the comparison could not be made; check by hand) |

When `warnings` has `production_features_changed`, the global supervisor tells
the owner before requesting `server.deploy`: without the adapter update the
deploy fails `build_failed` in `prepare` and production stays on the previous
release.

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

`supervisor_full_access` in it gates no code. It stays only because the
installed adapter still expects it; see
[Compatibility feature label](automated-deploy.md#compatibility-feature-label).

The release receipt and both image labels (`io.agent-q.supervisor-features`)
carry it, and `release-pair.py pull` refuses a receipt with another string.
The host `release.py` adapter is not in this repository. It **pins** the
string it expects and passes it to `release-pair.py pull` and to
`supervisor-release-cache.py --features`. In `prepare_fleet` it also refuses a
supervisor image whose feature label differs ("Unexpected supervisor feature
set"). So a commit that changes `CARGO_FEATURES` cannot deploy until the
owner updates the adapter. This happened with main `c7dd3944` (operation
`c79cf38b`, `build_failed`). That commit retired `supervisor_full_access`,
and production stayed on `a09fb704`.

The repository keeps the same string as `PRODUCTION_FEATURES` in
`scripts/release-pair.py`. The CI lint job runs
`python3 -I scripts/release-pair.py check-workflow`, which fails while the
workflow and the constant differ. A pull request that changes the production
feature string therefore changes both, and the change is visible in review.
`server.release_checks` reports `production_features_changed` for such a
candidate (see above).

### Owner steps when `CARGO_FEATURES` changes

Do this after the change merges and before the first `server.deploy` of a
commit that contains it. `$REV` is that qualified main commit.

1. Read the new string from the commit itself:

   ```sh
   git -C "$AQ_SERVER" fetch origin
   git -C "$AQ_SERVER" show "$REV:scripts/release-pair.py" > /tmp/release-pair.py
   NEW=$(python3 -I /tmp/release-pair.py features)
   echo "$NEW"
   ```

   It must equal `production_features.features` from
   `server.release_checks` for `$REV`.
2. Back up the adapter, then find every place it pins the old string. That
   includes the expected feature set in `prepare_fleet`, the `features`
   passed to `release-pair.py pull` and the `--features` passed to
   `supervisor-release-cache.py`:

   ```sh
   HC=~/.local/share/aq/deploy/host-control   # use the installation's own host-control path
   cp -p "$HC/release.py" "$HC/release.py.bak-$(date -u +%Y%m%dT%H%M%SZ)"
   grep -n "$OLD" "$HC/release.py"            # OLD: the deployed string, production_features.deployed_features
   ```

3. Replace each occurrence with `$NEW` (keep the order of the flags exactly
   as in the workflow). Then
   `python3 -m py_compile "$HC/release.py"`.
4. Leave the host service running. The adapter is read again for each
   operation. Request `server.deploy` for `$REV`. A rollback to a release
   built with the old string uses that release's prepared pair, so it does
   not depend on the pin.

Rollback of the adapter edit: copy the `release.py.bak-*` back. Until a
release with the new string is deployed, the old pin stays correct for
redeploying the previous release.

## AQ immutable image preparation

The protected `server-image.yml` push run builds the server image and the
supervisor base on parallel runners. After both image checks succeed, it
uploads `release-<full SHA>-<run attempt>` with both OCI digests, the
revision, the production feature string and the workflow run identity. The
supervisor base contains `aq-supervisor-host` and the vendored `aq-playbooks`
CLI. The AQ fleet composition supplies the installed native executables and
their helper files. The `sha-<full SHA>` tags are for discovery and the older
server-only timer uses `:main`.

The AQ `release.py` adapter lives on the deployment host. To install the
preparation change, use a qualified main checkout and the **host service's**
existing GitHub and GHCR read identities. The GitHub identity needs Actions
read access to `aq-platform/aq-server`. The host needs Python 3, `gh` and Docker.
Back up the existing adapter before editing it.

```sh
HC=~/.local/share/aq/deploy/host-control
cp -p "$HC/release.py" "$HC/release.py.before-immutable-images"
install -m 0644 scripts/release-pair.py "$HC/release-pair.py"
```

In the adapter's `prepare` step, retain the main-ancestry check, release
lock and state-format checks. Replace server tag resolution and the
`Dockerfile.supervisor-host` build with this call, using the requested full
`AQ_HOST_COMMIT` and the adapter's expected production feature string
([Production feature string](#production-feature-string)).

```python
helper = Path(__file__).with_name('release-pair.py')
pair = json.loads(subprocess.check_output([
    'python3', '-I', str(helper), 'pull', commit, features,
]))
```

Use `pair['server_ref']` for the server and `pair['supervisor_base_ref']` as
`SUPERVISOR_BASE_IMAGE` in the existing native-tools composition. The base
reference includes the OCI digest. Use the same approved files, permissions
and Docker paths from the installed fleet. Keep the build context limited to
those native files. The no-network native overlay can still use Docker build.

Before marking the staged pair ready, inspect the composed image for its
Docker image ID and verify it against the pulled base. `native_manifest` is
the path to a host-maintained JSON object mapping each approved executable's
absolute container path to its lowercase SHA-256 checksum. For Codex include
the CLI, `codex-code-mode-host`, `codex-path/rg` and `codex-resources/bwrap`.
For Claude include `/opt/claude/claude`. Take the paths and checksums from the
installed fleet's approved closure.

```python
subprocess.run([
    'python3', '-I', str(helper), 'verify-fleet',
    pair['supervisor_base_id'], fleet_id, str(native_manifest),
], check=True)
```

The verification compares executable bytes, the supervisor MCP handshake and
tool list, and the playbooks CLI help against the pulled base. It checks the
native closure using the fleet's native UID. Propagate any helper failure as
a failed prepare. Write the staged pair atomically after verification and
the existing prepare checks succeed, with the receipt and both local image
IDs in the release metadata. Keep the existing preflight in its current
phase. Require those prepared values in the normal activation path and
discard any stale ready marker for the target before preparing.
A missing or expired receipt, an unsuccessful workflow, and revision,
feature or digest mismatches must fail preparation. Keep the previous approved
pair for the existing rollback path, including releases prepared before
immutable images were available. If the activation command uses
`docker compose up`, pass `--no-build` so it starts the prepared images.

For qualification, select a real main push that `server.release_checks`
reports as qualified and capture its run URL, receipt and both image digests.
Request that commit with `server.deploy` through the global supervisor and
retain the operation ID and host logs. Record `pair['pull_seconds']`, time the
native Docker composition separately and record activation wall time through
the readiness and fleet checks. Confirm the live server `source_revision`,
the live supervisor image revision label and fleet health. Keep the full
prepare log and plain BuildKit output for that operation so the pull and
native-only composition are visible. Rehearse the existing preflight and
rollback against the retained previous pair before promoting the change.

## Related

[Global supervisor host execution](host-exec.md) documents the separate
owner-enabled shell service and its kill switch.

`docs/operations/automated-deploy.md` describes the aq timer that
deploys `:main` images; use `aq-host-control` instead of, not alongside, such a
timer, or the two will fight over which build runs.

## Published image deployment and worker rollouts

For a Compose installation, configure the host daemon's `image_deploy` command
as shown in [the host configuration](../../deploy/host-control.example.toml).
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

Install `worker-rollout.py` and the existing `ms1-worker-deploy.py` on the host.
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
