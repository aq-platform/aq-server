# AQ base template: publish, configure and confirm

Project environments (spec 0017) are built on the AQ base template. The server
learns the base only from its vault config: at startup it records the
`[environment_base]` table as the newest base version. Until a base is
recorded, every `environment try` is refused with `no_base_template` ("no AQ
base template is admitted yet") and every `environment.build` fails at its
`base` step.

## What CI publishes

On each protected `refs/heads/main` push, `server-image.yml` runs the
`environment-base` job (build AQ base template) beside the server and
supervisor builds. It builds from the vendored aq-worker revision
(`vendor/aq-worker-source.tar.gz`, checked against
`vendor/worker-candidate.sha256`) with that revision's own packaging
(`packaging/sandbox`, `scripts/package-sandbox.py`, its `pins.json` and harness
catalog). `scripts/environment-base.py` fetches and checks the pinned public
inputs, and builds `aq` (aqv2) at the worker's pinned aq-server commit with
the worker's `build-aqv2.sh`.

| Image | Content |
| --- | --- |
| `ghcr.io/aq-platform/aq-base/aq-sandbox-os@sha256:…` | Debian Bookworm (pinned digest and snapshot), Git, patched tmux 3.4, bubblewrap, users `runner` (10001) and `agent` (10002) |
| `ghcr.io/aq-platform/aq-base/aq-sandbox-runtime@sha256:…` | `/opt/aq` only: aq-worker, aq-session-host, aq-git, `aq`, Node and the pinned harnesses (Codex, Claude Code, OpenCode, Antigravity, Gemini CLI), with `manifest.json` |
| `ghcr.io/aq-platform/aq-base@sha256:…` | The base: the OS with the runtime's `/opt/aq` copied in |

All three are pushed by digest only, with no tags. The job pulls the pushed
base and checks it: Bookworm, agent uid 10002, `git`, `tmux`, `bwrap` and
`aq-worker`. It then reads `/opt/aq/manifest.json` from the base and renders
the server block from it. The run records:

- a `::notice` titled **AQ base template** with `repo@sha256:…` and the
  harness versions;
- the job summary, with the ready-to-paste `[environment_base]` block;
- the artifact `environment-base-<commit>-<attempt>`: `environment-base.toml`
  (the block), `environment-base.json` (the same values), `bundle-manifest.json`
  and `source.json` (worker revision and archive digest).

The job does not gate the server pair, and a base never reaches the host by
itself. The owner adopts one by editing the config.

The images contain public inputs only. If the new GHCR packages are private,
make `aq-base` visible to the build nodes before configuring it, or give
those nodes pull access. A build node pulls the base when it builds a project
environment.

## Add or update `[environment_base]` on the host

`deploy/environment-base.example.toml` shows the shape. Take the real block
from the run that built the server you deploy (same commit). Use the job
summary or download the artifact:

```sh
gh run download <run id> --repo aq-platform/aq-server \
  --name environment-base-<commit>-<attempt> --dir /tmp/environment-base
cat /tmp/environment-base/environment-base.toml
```

1. Find the effective vault `config.toml`, as in
   [automated deploy](automated-deploy.md): `/vault/settlement/config.toml`
   when it exists, otherwise `/vault/config.toml`. Save a copy beside your
   other rollback files.
2. Add the block as one top-level table. If `[environment_base]` is already
   there, replace that whole table: TOML allows a table only once. Write
   through the existing file so a bind mount keeps its inode, for example
   `cat new.toml > "$config"`. The table has exactly `id`, `image` and
   `harnesses`. An unknown key, a tag in place of `@sha256:` or a second table
   stops the server at startup with a config error.
3. Restart the server so it reads the config, for example
   `aqc restart server` with the live stack's Compose command (`aqc`, see
   automated deploy A6). A deploy of a new server image also restarts it.

The server must be built with `project_environments`; the production
`CARGO_FEATURES` in `server-image.yml` include it. A server built without that
feature does not know the table and refuses the config.

## Confirm the base was admitted

When the configured digest differs from the newest recorded base, the server
logs this at startup:

```
INFO … AQ base template admitted from the boot config base=ghcr.io/aq-platform/aq-base@sha256:…
```

```sh
aqc logs server 2>&1 | grep 'AQ base template admitted from the boot config'
```

A restart with the same digest records nothing and logs nothing. To confirm
the base at any time, check the newest base version (no project):

```sh
aqc exec -T postgres sh -ec '
  export PGPASSWORD="$(cat /run/secrets/postgres_password)"
  exec psql -w -U agent_q -d agent_q -c "SELECT environment_id, version, image, harnesses, admitted_at
    FROM environment_versions WHERE project_id IS NULL ORDER BY admitted_at DESC LIMIT 1"'
```

Its `image` must be the configured `repo@sha256:…`. After that,
`aq environment try` from a task sandbox queues a job instead of answering
`no_base_template`.

## Changing or removing the base

- **Update.** Replace the table with a newer run's block and restart. The new
  digest is recorded as the next `aq-base` version. Projects whose
  environments were built on the previous base receive
  `aq.environment.base_changed` once, so they can rebuild.
- **Roll back.** Put the older block back and restart. A digest that differs
  from the newest one is recorded again as the newest version.
- **Remove.** Deleting the table does not delete recorded bases. The newest
  recorded base stays in use.
