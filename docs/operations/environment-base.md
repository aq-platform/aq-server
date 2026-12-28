# AQ base template: publish, configure and confirm

Project environments (spec 0017) are built on the AQ base template. The base
and the nodes that build on it are the Setting `global.environments`, which an
owner or the global supervisor sets with `settings.set`. Nothing is read from
a host file and no restart is needed. Until a base is set, every
`environment try` is refused with `no_base_template` ("no AQ base template is
admitted yet") and every `environment.build` fails at its `base` step.

| Field | Value |
| --- | --- |
| `global.environments.base` | `null`, or `{id, image, harnesses}`: the base template. `image` is `repo@sha256:…`, never a tag. |
| `global.environments.builders` | The IDs of the enrolled nodes that may claim and complete `environment.build` and `environment try` jobs. |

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
the Setting value from it. The run records:

- a `::notice` titled **AQ base template** with `repo@sha256:…` and the
  harness versions;
- the job summary, with the value of `global.environments.base` and the OS and
  runtime images it was composed from;
- the artifact `environment-base-<commit>-<attempt>`: `environment-base.json`
  (the Setting value), `bundle-manifest.json` and `source.json` (worker
  revision and archive digest).

The job does not gate the server pair, and a base is not adopted by itself:
an owner or the global supervisor sets the Setting.

The images contain public inputs only. If the new GHCR packages are private,
make `aq-base` visible to the build nodes before configuring it, or give
those nodes pull access. A build node pulls the base when it builds a project
environment.

## Set the base and the builders

`deploy/environment-base.example.json` shows the shape of the base. Take the
real value from the run that built the server you run (same commit). Use the
job summary or download the artifact:

```sh
gh run download <run id> --repo aq-platform/aq-server \
  --name environment-base-<commit>-<attempt> --dir /tmp/environment-base
```

Set it at the revision `settings.get` answers, then name the builder nodes
(`worker.list` returns their IDs):

```sh
revision() { aq --json settings get global.environments | jq -r '.data.revision'; }
aq settings set global.environments.base \
  --value "$(cat /tmp/environment-base/environment-base.json)" \
  --expected-revision "$(revision)" --reason "AQ base template of <commit>"
aq settings set global.environments.builders --value '["<node id>"]' \
  --expected-revision "$(revision)" --reason "Template builder"
```

The base has exactly `id`, `image` and `harnesses`. An unknown field, a tag in
place of `@sha256:` or a builder that is not an enrolled node is refused with
`invalid_setting`, and nothing changes. Every node asks for jobs; the Setting
decides which nodes the server hands them to. A node it does not list is
refused at `claim` and `complete` (403), and asks again later, so a newly
listed node starts building without a restart.

The server must be built with `project_environments`; the production
`CARGO_FEATURES` in `server-image.yml` include it. A server built without that
feature does not have the Setting.

## Confirm the base was admitted

When the image digest differs from the newest recorded base, the set records
the next base version in the same transaction and the server logs:

```
INFO … AQ base template admitted base=ghcr.io/aq-platform/aq-base@sha256:…
```

Setting the same digest again records nothing. To confirm the base at any
time, read the Setting, or check the newest base version (no project):

```sh
aq settings get global.environments
aqc exec -T postgres sh -ec '
  export PGPASSWORD="$(cat /run/secrets/postgres_password)"
  exec psql -w -U agent_q -d agent_q -c "SELECT environment_id, version, image, harnesses, admitted_at
    FROM environment_versions WHERE project_id IS NULL ORDER BY admitted_at DESC LIMIT 1"'
```

Its `image` must be the `repo@sha256:…` you set. After that,
`aq environment try` from a task sandbox queues a job instead of answering
`no_base_template`, and a listed builder claims it.

## Changing or removing the base

- **Update.** Set `global.environments.base` to a newer run's value. The new
  digest is recorded as the next `aq-base` version. Projects whose
  environments were built on the previous base receive
  `aq.environment.base_changed` once, so they can rebuild.
- **Roll back.** Set the older value again. A digest that differs from the
  newest one is recorded again as the newest version.
- **Remove.** Setting the base to `null` does not delete recorded bases. The
  newest recorded base stays in use.
