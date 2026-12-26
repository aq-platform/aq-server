# Development

## Prerequisites

- Rust 1.96.1 (pinned by `rust-toolchain.toml`; rustup installs it automatically).
- Docker with Compose 2.24.4 or newer (`!override` support). Under WSL2, use
  Docker Desktop's WSL integration.
- Python 3.12 or newer, and `curl` (used by the integration/update scripts).

## Run the stack

```sh
scripts/dev-up
```

This prepares private, gitignored `secrets.dev/` and `state.dev/` directories,
then builds and starts PostgreSQL, aq-graph, a supervised aq-git service, and
the server using `compose.yaml` plus `compose.dev.yaml`. Use `scripts/dev-up -d`
to run in the background. Keep the checkout in the WSL2 Linux filesystem and
enable Docker Desktop integration for that distribution. The admin listener is on
`http://127.0.0.1:8080` and the worker listener on `http://127.0.0.1:8081`,
both bound to loopback only. The generated vault is `state.dev/vault/`, based
on `vault.example/`, with dev auth as `owner@localhost` and graph/Git adapters.
Graph is available on loopback port 8741; its public API requires the private
`secrets.dev/graph_token`. Git exposes only a private Unix socket shared with
the server. Server and Git run as UID/GID 10001. Git state and source staging
share one private named volume at `/var/lib/aq`, allowing atomic renames between
them. The socket, runtime vault and server token copy use separate private named
volumes. A one-shot initializer creates only these project volumes as UID 10001
with mode 0700 and copies configuration/token atomically with mode 0600. It has
no network and exits before runtime services start. It refuses changed retained
configuration or tokens; it does not recursively change source ownership.
The original host vault and credentials remain owned by the host user. Graph
runs as that host UID to read its private token.

The graph build uses revision `225329cd6acf5a775fd2a0b016dd1c45fb16c79b`;
Git uses the same server image, whose retained candidate is pinned by
`vendor/git-candidate.json`. Its explicit Git executable is
`/opt/aq-git-runtime/bin/git`; the shared private paths are `/var/lib/aq/git`,
`/var/lib/aq/source-staging`, and `/run/aq-git/central.sock`.
`AQ_SERVER_IMAGE` and `AQ_DEV_GRAPH_IMAGE` explicitly select prebuilt images
(use immutable digests for reproducible runs). `AQ_DEV_STATE_DIR`,
`AQ_SECRETS_DIR`, and `COMPOSE_PROJECT_NAME` select an independent stack.
`AQ_DEV_ADMIN_PORT`, `AQ_DEV_WORKER_PORT`, and `AQ_DEV_GRAPH_PORT` override
the loopback ports. Existing credentials and generated configuration are
preserved on replay; a differing vault is refused rather than overwritten.
An older development stack using host bind mounts should remain intact: use
fresh state, secrets and a Compose project for this volume layout.

PostgreSQL and the private runtime volumes persist between `scripts/dev-up`
runs. To remove the selected project's volumes (this deletes its dev data):

```sh
python3 scripts/dev-stack.py down -v
```

PostgreSQL only reads the password when it first initializes the volume. If you
delete or regenerate `secrets.dev/postgres_password` while an old volume exists,
the server fails with password authentication errors until you reset the volume
as above.
The host seed receipt and saved worker credential also belong to the old
database; preserve them and choose fresh state/secrets for a clean initialization.

Cloudflared is disabled in development (it sits behind the `tunnel` profile).

To check readiness from the loopback-only endpoint inside the server:

```sh
python3 scripts/dev-stack.py readiness
```

Export the paths printed by `scripts/dev-up --init-only` if invoking Compose
directly. The readiness command reports `dependencies.graph` and
`dependencies.aq_git` as `ready` or `degraded`, and exits nonzero when either
dependency or the database is unavailable. It invokes `aq-server dependency-readiness`
against the loopback-only `/dependency-readyz` surface. The updater's `/readyz`
and `aq-server readiness` retain their original database-only report and schema.
Graph uses its own `aq_graph` database and non-superuser role, with a separate
private password; the server never reads its tables. An existing Graph database
with a different owner is preserved and refused; use a fresh Compose project.
Git's supervisor restarts a crashed
`serve` child after five seconds; Compose restarts the supervisor if it exits.
The pinned Git process contains a guard and a serving engine. Engine failure
is recovered by the guard and supervisor; loss of the guard or entire container
may leave a Git recovery fence and require the component's explicit operator
recovery procedure. The supervisor never clears a recovery fence automatically.

## Seed the designated scratch project

The owner must choose the GitHub repository and base branch. No repository,
branch, or credential reference is selected by default. After starting the stack:

```sh
export DEV_SCRATCH_REPO_URL=https://github.com/OWNER/DESIGNATED-SCRATCH.git
export DEV_SCRATCH_BASE_BRANCH=OWNER_DESIGNATED_BRANCH
export DEV_SCRATCH_CREDENTIAL_REF=none
python3 scripts/dev-stack.py seed
```

`none` is an explicit choice for a public repository. The pinned Git candidate
rejects named credential profiles; private authenticated remotes require a
separately qualified candidate. URLs containing credentials are rejected.
The seed registers the remote/base ref through Git, creates one graph task
and creates one revisioned project binding through the public owner API. It
seeds no roles or profiles: the server installs its default role, intelligence
and execution documents at start
([operator's guide](operations/profile-catalogs.md)). It does not fetch or publish.
Stable IDs and operation receipts make retries safe. Changing seed inputs
is refused; use a new state directory **and** Compose project to start fresh.
For nondefault ports, set `AQ_DEV_SERVER_URL`, `AQ_DEV_WORKER_URL`, and
`AQ_DEV_GRAPH_URL` explicitly.

After the seed succeeds, the command enables the local human settlement owner
and restarts the server gracefully. `python3 scripts/dev-stack.py settlement`
replays that activation independently after a completed seed. PostgreSQL exposes
a real Unix socket through a named volume at `/run/aq-postgresql`; its directory
is owned by PostgreSQL with mode 0755 and the server mounts it read-only. The
initializer creates a non-superuser `aq_playbook` role owning only the
`aq_playbooks` engine schema in the same `agent_q` database as the server. A
separate database would fail the supported runtime's same-database guard.
The role also receives database `CREATE`, required by the engine's startup
`CREATE SCHEMA IF NOT EXISTS`; it receives no grants on AQ's public tables.
Fresh databases require SCRAM authentication for local connections as well.

The generated `human_review_v2` vault lives in the runtime volume at
`/vault/settlement/config.toml`. The host `state.dev/settlement.json` pins the
actual owner UUID, namespace, socket UID, grant UUID and a fixed 23-hour grant
deadline. Independent engine and bridge keys and the engine password are
generated once under `secrets.dev/`. The initializer copies the DSN, keyring,
raw bridge key and compiled artifact into server-owned mode-0600 single-link
files; their values never appear in the generated Compose environment.
Replay preserves these pins and never renews an expired or revoked grant.
Changed retained files are refused; use fresh state, secrets and a Compose
project for a new configuration.

The checked-in `scripts/dev-playbook-artifact.json` is generated by
`cargo run --locked --offline -p aq-server --example development_inert_playbook`.
It is a labelled inert definition with no commands, triggers or automatic
admissions. Its grant permits only `operation.get` for the seeded task. This
activates the supported decision and settlement HTTP owners without creating
fake reports, approvals or completed tasks. A real retained result and human
review are still required to settle work.

The seed enrolls an
offline `e0-local-development` worker because binding validation requires a real
worker identity. Its credential is kept in private `secrets.dev/dev_worker.json`
and never printed. New credential files are published atomically. Replay checks
the saved node identity and authenticates it with a correlated worker probe,
without marking the worker online. Missing, malformed or stale credentials are
refused while preserving identities. Recover the original credential, or use
fresh state, secrets and a Compose project; seed does not silently enroll a
replacement node. Configure an actual worker for MS0/AQ; any other registered
project is bound with `scripts/bind-project.py PROJECT_ID` (dry run; `--apply`
saves the binding and prints the `[profiled_execution] projects` entry). E0
establishes local service integration, not a model-backed execution claim.

Run the disposable acceptance test without a designated GitHub repository:

```sh
scripts/compose-smoke.sh dev
```

`compose_dev_reaches_ready_with_graph_and_git` uses its own local bare Git
repository, project, state, ports, containers and database volume. It verifies
UID 10001, private directory ownership and seed replay, kills the Git child,
observes degraded readiness and a new healthy
process, then tests graph outage/recovery and removes its Compose resources.
It also activates and restarts the settlement owner, checks retained pins and
private file ownership, reads the real empty decision inbox, and checks the
reconcile owner's typed absent-completion and malformed-body refusals. This
fresh-stack smoke qualifies route availability; successful completion of a
reviewed execution remains the I0 integration scenario.
Explicit preloaded server/Graph image inputs can avoid rebuilding those candidates.

## Run a worker from source

```sh
scripts/dev-worker
```

With no worker config yet, it prints how to enroll:

```sh
curl -fsS -X POST -H 'X-AQ-Request: 1' http://127.0.0.1:8080/api/enrollments
scripts/dev-worker enroll --server http://127.0.0.1:8081 --name "$(hostname)"
```

Paste the returned `code` when prompted. Run `scripts/dev-worker` again to
connect and heartbeat. `GET /api/workers` shows the worker as `online`.

The command verifies and extracts the immutable source candidate described by
`vendor/worker-candidate.json`, then runs its independent Cargo workspace. It
does not read a sibling checkout. `AQ_WORKER_BIN=/absolute/path/to/aq-worker`
explicitly selects a development executable; the command prints that override.
Official artifact checks reject local executable/source overrides.

Run `python3 scripts/test-worker-merge-checkpoint.py --checks` after refreshing
the worker pin. It verifies and extracts that archive into `/tmp`, adds only
aq-server's regression tests, and runs the channel and node suites with the
locked dependencies. The tests cover clean merges with migrations and both
parents, failure diagnostics, task-ref reconciliation and idempotent retries.
`--checks` also checks worker formatting and strict Clippy. Cargo output and
downloads stay under `/tmp`; the checkpoint runtime CI job runs the suites too.

## Re-pin the aq sandbox template or session-host helper

On the `aq` stack the sandbox template image digest and the session-host
helper pin (`aq.host/aq-session-host`: digest, bytes, path) sit inside
several definition bodies of the vault config and in the node's `native.json`.
`scripts/repin-template.py` rewrites both consistently: changed bodies get
a new version, every reference follows, and the `[profiled_execution]` and
`[intelligence]` revisions go up by one. It changes nothing in place. Like
`scripts/repin-project.py` (project commit pins), it needs the server
recreated afterwards. The server is unavailable for about a minute.

Paths below are the aq defaults. `compose.sh` is the copy your rollout uses
(see [the live authoring runbook](operations/0013-live-authoring-runbook.md),
4.3). Run everything as the stack's operator.

```sh
B=~/.local/share/aq
N=$B/node/config                          # installed node files
W=$B/runtime-manual/aq-worker              # the installed node executable
OUT=$B/repin-$(date -u +%Y%m%dT%H%M%SZ)   # new, private output directory
API=http://127.0.0.1:28080
```

1. **Build and push.** Template: build and push the image, then note its
   `sha256` digest (64 hex characters) and the digest it replaces (the one in
   the current config). Helper: build it in the worker checkout with
   `cargo build --release --locked -p aq-session-host` and copy the binary to
   its permanent path (the path is recorded in the config). Keep the previous
   helper binary and the previous image: rollback needs them.

2. **Save the current files.**

   ```sh
   mkdir -p -m 0700 "$OUT" "$OUT/before"
   docker exec aq-server-1 cat /vault/settlement/config.toml > "$OUT/before/config.toml"
   cp -p "$N"/*.json "$OUT/before/"
   chmod 0600 "$OUT"/before/*
   ```

3. **Run the script** on those copies. Give `--template-digest` with
   `--old-template-digest` (both 64 lowercase hex, no `sha256:`), and/or
   `--helper-path`. It refuses when nothing would change.

   ```sh
   scripts/repin-template.py "$OUT/before/config.toml" "$OUT/before/native.json" "$OUT/new" \
     --template-digest NEW_HEX --old-template-digest OLD_HEX \
     --helper-path /path/to/new/aq-session-host
   ```

   It prints id, old and new version and digest for each changed body, and the
   new revisions. `$OUT/new` receives `config.toml`, `native.json`,
   `composite.json`, `codex-composite.json` (when the config has that body) and
   `inventory.json`, each mode 0600.

4. **Check the node files.** `native.json` must be mode 0600 or `check-native`
   refuses it; the script writes it that way, so do not copy it without
   `cp -p`. Stop here if the check fails.

   ```sh
   ls -l "$OUT/new"/*.json
   "$W" check-native --config "$N/worker.toml" --native-config "$OUT/new/native.json"
   ```

5. **Write the vault config** (the previous one is kept beside it):

   ```sh
   tag=$(date -u +%Y%m%dT%H%M%SZ)
   image=$(docker inspect aq-server-1 --format '{{.Config.Image}}')
   docker run --rm -i --user 10001 --entrypoint sh -v aq_dev_vault:/vault "$image" \
     -c "umask 077; cp -p /vault/settlement/config.toml /vault/settlement/config.toml.bak-repin-$tag && cat > /vault/settlement/config.toml.next && mv /vault/settlement/config.toml.next /vault/settlement/config.toml" \
     < "$OUT/new/config.toml"
   ```

6. **Recreate the server** so it loads the config, and wait for it to be
   healthy (`--force-recreate` is required: without it nothing is reloaded):

   ```sh
   compose.sh up -d --no-deps --no-build --force-recreate --wait --wait-timeout 300 server
   curl -fsS "$API/healthz"; echo
   ```


7. **Register** the new registry revision (owner request, CSRF header
   required; answers `{"installed":true}`):

   ```sh
   curl -fsS -X POST -H 'X-AQ-Request: 1' -H 'Content-Type: application/json' -d '{}' \
     "$API/api/intelligence/register"
   ```

8. **Install the node files** (the node service must not be mid-attempt;
   stop it first if one runs), then **restart the worker**:

   ```sh
   systemctl --user stop aq-node@aq.service
   install -m 0600 "$OUT"/new/{native,composite,inventory}.json "$N"/
   [ -f "$OUT/new/codex-composite.json" ] && install -m 0600 "$OUT/new/codex-composite.json" "$N"/
   systemctl --user start aq-node@aq.service
   systemctl --user status aq-node@aq.service
   ```

   `adapter.json` does not change. If a controller was started by hand with
   `scripts/demo.sh node`, use `scripts/demo.sh node-stop` and
   `scripts/demo.sh node` instead of systemd.

**Roll back** by re-pinning forward. The script only raises revisions and the
server refuses changed content under an old version, so putting the old
`config.toml` back is not a rollback. Repeat steps 2 to 8 with the values
swapped: `--template-digest OLD_HEX --old-template-digest NEW_HEX` and
`--helper-path` set to the kept previous helper binary. The first run's
`$OUT/before` files and `config.toml.bak-repin-<time>` stay as the record of
the old state. If the failure is before step 5, nothing is changed: delete
`$OUT/new`. If it is after step 5 but before step 8, the vault config and
server already carry the new pin and the node files the old one: finish
step 8 or re-pin back.

## Simulating another user

Dev auth treats every request as the vault's `dev_email`. To act as a viewer
(or any other user), send the `X-AQ-Dev-Email` header:

```sh
curl -H 'X-AQ-Dev-Email: viewer@example.com' http://127.0.0.1:8080/api/me
```

Dev auth is refused in production: the server will not start with
`environment = "production"` and `auth.mode = "dev"`. In addition,
`compose.yaml` sets `AQ_DEPLOYMENT=production` on the server. With that
variable set, the server exits with status 2 unless the vault has
`environment = "production"` and a non-dev `auth.mode`, so a development vault
such as `vault.example/` cannot be mounted into the production stack by
mistake. `compose.dev.yaml` overrides it to `development`.

The vault's `[server] public_origin` is the CSRF origin. `scripts/dev-stack.py
prepare` derives it from `AQ_DEV_SERVER_URL` (else
`http://127.0.0.1:$AQ_DEV_ADMIN_PORT`) when it first writes the vault, so a stack
published on another port (AQ: 28080) accepts its own browser writes. A replay
keeps the first origin. With `AQ_DEV_REPLACE_OPERATOR_SECTION=1` a new origin is
written to both copies the server may read: `config.toml` and the settlement
copy (`/vault/settlement/config.toml`). Dev auth alone also accepts the other
loopback spelling of that origin (`localhost` for `127.0.0.1`, same port).

## Human read capacity

One dashboard page issues 3 to 6 reads at once. These gates queue a burst
briefly (FIFO, at most 2 s, `crates/aq-server/src/read_gate.rs`) and refuse
only real overload, with the retryable 503/429 each route already used:

| Reads | Run at once | Also wait | Database pool |
| --- | --- | --- | --- |
| `/api/human/projects/...` (Graph tasks and knowledge) | 4 | 12 | 4 connections |
| `/api/playbooks/inspection/...` | 2 | 8 | bridge pool, 2 |
| `/api/v1/terminals/.../tail`, info, output | pool-bound | - | 4 connections; tail waits up to 1 s for the node lock |

Playbook inspection no longer also takes the playbook work budget (2).

The other playbook driver routes (`crates/aq-server/src/playbooks/api.rs`)
have three lanes that refuse at once when full: run work (starts, admission
retries, drive, recovery, installs: 2 at once), control (stop, revoke,
cancel, deactivate: 2) and reads (every `GET`, such as `/api/playbooks/status`,
`/bindings/{id}`, `/runs/{id}` and `/admissions/{id}`: 4). A read never takes a
run-work place, so the deployment and run pages load while starts fill run
capacity. A refusal is 429 `playbook_capacity_exhausted` with
`Retry-After: 1` and a `reason` naming the lane: `run_capacity`,
`read_capacity` or `control_capacity`. The inspection gate above answers
`read_capacity`. These places bound requests, not how many runs execute.

Terminal output uploads use four reserved database connections, a bounded admission
queue, and a 3.75-second total request budget. Authentication and dispatch share
the handler budget; output watermarks are committed together for a batch.
`attempt.activity` and the project attempt-activity HTTP read expose the latest
parsed ingress refusal as `activity.telemetry_ingress_refusal` (route, status,
reason and timestamp). This process-local cache retains at most 256 attempts and
clears on restart. UUIDs extracted from refused bodies are labelled
`identity: "claimed"`; they are diagnostic context, never recovery authority.
Refusals before body extraction cannot be attributed to an attempt and remain in
platform ingress logs and counters. Recent ingress refusals hold the stall ladder
while observation evidence is degraded, including pending nudges and notifications.

## Checkpoint recovery

The checkpoint recovery sweep accepts a top-level vault `config.toml` key,
`checkpoint_recovery_projects = ["<project UUID>"]`. It filters candidates by
the attempt's pinned project before pagination. Omitting the key or setting
`checkpoint_recovery_projects = []` keeps the global sweep enabled. Restart the
server after changing the vault configuration. This only scopes the recovery
sweep; checkpoint evaluation and its existing action guards are unchanged.

## Tests

```sh
eval "$(scripts/test-db)"   # disposable PostgreSQL on 127.0.0.1:55432
# One test binary, or one module of it, while iterating (incremental rebuilds
# take seconds; AGENTS.md "Running a subset" lists the binaries and filters):
cargo nextest run -p aq-server --test it_dashboard
cargo nextest run -p aq-server --test it_dashboard -E 'test(/^dashboard_actions::/)'
# The whole suite, as CI runs it (nextest: one process per test, in parallel):
cargo nextest run --workspace --locked --no-fail-fast
cargo test --workspace --locked --doc   # nextest skips doctests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
python3 scripts/check-test-targets.py
```

Install nextest once with `cargo install --locked cargo-nextest` (or the
prebuilt binary from <https://nexte.st>). `cargo test` still works; it runs the
test binaries one after another, so a full run is much slower. Test groups
(tests that must not run concurrently) and slow-test reporting live in
`.config/nextest.toml`. A slow test is reported, never stopped. The build
rules (incremental builds, a private target directory per worktree, where new
tests go, size and CI-time budgets) are in
the "Build health" section of [`AGENTS.md`](../AGENTS.md).

## Database migrations

`crates/aq-server/migrations/` is the migration manifest. Its SQL filenames,
sorted lexically, must be exactly `0001_description.sql`, `0002_description.sql`,
and so on, with four decimal digits, a lowercase description, unique numbers,
and no gaps. Cargo's `build.rs` rejects duplicates, gaps and invalid ordering
before compiling the server. CI also runs `python3 scripts/migration_catalog.py`
and the focused catalog regressions.

Use provisional numbers while developing. Merge the current target branch
and resolve conflicts before renumbering the branch's new migrations.
Follow the [handoff procedure](../AGENTS.md#adding-a-migration) for the exact
commands and managed checkout instructions. Never renumber or edit a migration
already applied to a database. Add a new migration instead.

A migration has no final number until it lands. Delivery numbers a branch's
migrations after main's newest when it lands the result
(`branch.renumber_migrations`), and the merge queue and main check that tree
with the strict catalog rules above. A pull request is checked as it would
land: each of its CI jobs that reads the migrations first runs
`python3 scripts/renumber-migrations.py --base 'HEAD^1'` on its own checkout
(the `land-migrations` step in `ci.yml`), so main taking the branch's number in
the meantime fails no check and needs no push.

For downstream projects, see [Version preparation during delivery](operations/version-preparation.md)
for project settings, independent sequences, linked values and CI checks.

Each migration must set `meta.state_format_version` to its number in the same
transaction. `store.rs` registration, `STATE_FORMAT_VERSION`, and
`READABLE_STATE_FORMATS` are generated from this directory at build time; do not
edit them when adding a migration. SQL remains embedded in the binary, and Docker
copies the entire crate tree. No generated registry is checked in.

Server image labels use the same catalog. Release, dev-stack and smoke entrypoints
derive the build argument automatically. For a direct Docker build use:

```sh
docker build --target server \
  --build-arg AQ_STATE_FORMAT="$(python3 scripts/migration_catalog.py)" .
```

For direct development Compose builds export
`AQ_STATE_FORMAT=$(python3 scripts/migration_catalog.py)` first. Docker's server
build rejects a missing or stale value against the compiled catalog, so the image
label always agrees with the release manifest. No numeric Dockerfile default
needs to change when adding a migration.

## Smoke test

```sh
scripts/smoke
```

Builds the daemon and pinned standalone worker from a frozen source snapshot,
then starts a uniquely named disposable Compose project with Docker-assigned
loopback ports. It enrolls the worker, verifies heartbeat/probe/protocol
rejection, restarts the daemon and database, checks the same saved node identity
reconnects, and revokes the credential. The worker must exit with code 3.
Existing development services can remain running.

`AQ_SMOKE_SERVER_IMAGE` and `AQ_SMOKE_WORKER_IMAGE` select a prebuilt pair.
`AQ_SMOKE_OFFICIAL=1` requires both to be digest references and rejects local
worker overrides. The worker's embedded source manifest must match the selected
candidate. `AQ_SMOKE_EVIDENCE_DIR` selects the retained log/identity directory;
otherwise its temporary path is printed. Disposable resources are removed.

```sh
scripts/execution-smoke
```

This uses the same assembly and additionally runs the real standalone runtime
with a deterministic child. It cancels an offer before acquisition, executes a
different offer, loses acceptance/report responses, checks one launch and a
durable accepted result, replays the report, and restarts the daemon. Synthetic
assignment creation is development-only. This fixture does not certify graph
completion, real model harnesses, hosted access or host-power-loss recovery.

```sh
scripts/recovery-smoke
```

The 20-case recovery matrix builds the pinned worker and a separate daemon image
with `recovery-test-support`. It injects launch-boundary crashes, transport loss,
expiry, cancellation races, database lock waits and bulk saturation through
observable barriers. A historical worker also attempts to read journal format 2.
`AQ_RECOVERY_EVIDENCE_DIR` selects retained evidence; owned containers and volumes
are removed. The production daemon image excludes these clock/load controls.
This qualifies the cooperative Linux guardian profile for runtime-process
restart. Guardian loss retains uncertainty; whole-container reattachment and
physical suspend/power-loss remain separate work.

Run the additional daemon regressions with
`cargo test --workspace --features recovery-test-support --locked` against the
disposable test database. The [agent graph contract](../protocol/agent-access/v1/README.md)
has a separate offline conformance suite with pinned developer dependencies.
CI runs the contract suite and container recovery matrix as separate jobs, and
keeps the ordinary daemon tests alongside the recovery-feature regressions.

## Update lifecycle suite

```sh
scripts/update-lifecycle
```

Proves the host updater against real images, a real registry, the production
`compose.yaml` and real PostgreSQL. It builds `aq-updater` with the
`test-verifier` feature in a private target directory, starts a uniquely named
throwaway `registry:2` on a Docker-assigned loopback port, and builds and pushes server
images for 0.1.0, 0.1.1 and a broken 0.1.2, each with a manifest signed by a
throwaway test key and its `release` image. Under the Compose project
a uniquely named disposable project with a production-shaped vault it checks, through
`aq-updater status` and `aq-server readiness`: a first install, an upgrade, a
rollback of the broken release, recovery after `kill -9` mid-update, refusal of
a release that cannot read the installed state format, refusal of a downgrade
requested through the spool, and that the database survives all of it.
It also starts from a fresh host: the updater's first `run --once` creates the
spool and a `release.env` with a placeholder image, which is what lets Compose
start postgres before any release is installed. The independently pinned worker
candidate remains unchanged across these synthetic server versions. A future
state-format refusal always tests the current format plus one. Disposable
resources are removed on exit.
It ends with `update-lifecycle: PASS` or names the failed step; on failure its
logs are copied to a kept `${TMPDIR:-/tmp}/aq-update-lifecycle-logs.*`
directory, whose path it prints. Public manifests, runner/image identities and
logs are also retained on success (`AQ_UPDATE_EVIDENCE_DIR` selects the destination).
The first run compiles all dependencies;
later runs reuse BuildKit cache mounts.
Independent preparation runs in the background: the `aq-updater` build
alongside image A's server build, and the pinned worker image (built once,
tagged for every release) alongside the B and C0 server builds, which stay
in order on the shared cargo cache. Releases are pushed and published once
their images exist. Each step's, background job's and the whole suite's wall
time is printed at the end and kept as `timings.tsv` in the evidence directory.

## Releases and operations

[`docs/operations.md`](operations.md) covers the CI, release and promote
workflows, cutting a release, and installing and running the host updater
(`aq-updater`), including what to do when an update needs an operator.

`scripts/smoke` can also test prebuilt images instead of building: set both
`AQ_SMOKE_SERVER_IMAGE` and `AQ_SMOKE_WORKER_IMAGE` (tags or digest
references; missing ones are pulled). The release workflow uses this to smoke
test the exact pushed digests.

## Playbook binding intervals

Add `schedules` beside `binding` in a `[[playbooks.deployments]]` entry.

```toml
schedules = [{ key = "test", every_ms = 30000 }]
```

Keys are unique within each binding. Another binding can use the same key.
The namespace, binding, and key together identify the schedule subject. The
artifact declares an `aq.signal.reported` trigger and its playbook checks
`event.reference == "aq.schedule/test"`. Each occurrence starts triggers
only on the owning binding. Its first `subject.revision` is zero and the
revision advances with the scheduled intervals.

The driver polls at least twice as often as the shortest configured interval.
The first occurrence is due one interval after registration. After
an interruption the driver emits the latest missed occurrence and resumes
the original cadence. Keeping a declaration across restart preserves its
cursor. Changing its interval restarts that schedule's cadence.

The namespace owner can deactivate a binding with
`POST /api/playbooks/bindings/{id}/deactivate` and
`{"revision": 1}`, substituting the revision returned by
`GET /api/playbooks/bindings/{id}`. Deactivation removes its schedules and
blocks new starts on that binding, including across restart. Already started
runs retain their activation. Reactivating a binding restores its configured
schedules with a new cadence starting at activation.

## Production notes

`compose.yaml` is the production shape: no published ports, a read-only vault
mount, the updater spool from `$AQ_UPDATER_SPOOL` (`requests/` read-write at
`/updater/requests`, `status/` read-only at `/updater/status`), and secrets from
`$AQ_SECRETS_DIR` (`postgres_password`, `tunnel_token`). To check it:

```sh
AQ_SERVER_IMAGE=example/agent-q-server@sha256:$(printf '0%.0s' {1..64}) \
AQ_VAULT_DIR=/tmp/vault AQ_SECRETS_DIR=/tmp/secrets AQ_UPDATER_SPOOL=/tmp/spool \
  docker compose -f compose.yaml config
```

Compose bind-mounts secret files with their host permissions, so they must be
readable by the container users (the server runs as UID 10001). The server
entrypoint exports the database password as `PGPASSWORD` from the secret file
and uses a password-less `DATABASE_URL`, so the password needs no URL encoding.
The image sets `AQ_VAULT_DIR=/vault`; `aq-server healthcheck` reads the vault to
find the admin port.
