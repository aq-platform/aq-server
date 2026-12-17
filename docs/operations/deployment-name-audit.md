# Deployment names

Owner decision, 2026-12-11: remove `ms1` outright; there is no replacement
milestone name. For example, `aq-ms1-server` becomes `aq-server` and
`aq-ms1-internal-work` becomes `aq-internal-work`. Kept versions omit `prev`
and end in `YYYYMMDD`, for example `aq-internal-work-20261117`.
Historical evidence, migration files and dated plans retain their original names.

The server scripts now use `deploy.py`, `demo.sh`, `profiled.py`, `node-run.py`,
`task.py`, `stats.sh`, `repin-project.py`, `repin-template.py`, `release-pair.py`
and `release-images.py`. The release-pair helper is named for its purpose so
installing it beside the host's `release.py` adapter cannot overwrite the adapter.
Until the host migration, the image workflow publishes the same verified
receipt as both `release-<commit>-<attempt>` / `release.json` and
`ms1-release-<commit>-<attempt>` / `ms1-release.json`. The installed legacy
reader can keep using the second artifact. In a checkout, `scripts/ms1-release.py`
delegates to the sibling `release-pair.py` with the legacy names by default.
To read an older protected run directly with `release-pair.py`, set
`AQ_RELEASE_ARTIFACT_PREFIX=ms1-release` and `AQ_RELEASE_RECEIPT_FILE=ms1-release.json`.

## Existing host configuration

Renaming repository files does not migrate the host's units, directories,
volumes, images, admitted definitions or installed helper files. Keep the
existing host configuration until the separate host migration runs
([host-name-migration.md](host-name-migration.md), pending owner approval). In particular:

- `python3 scripts/deploy.py --config ~/.config/agent-q/ms1-deploy.toml status`
  reads the existing file. Keep its `[compose] project_name = "aq-ms1"`,
  `project_dir`, `files`, `env_files`, and `[deploy] state_dir` unchanged.
  The script derives the server and PostgreSQL container names from that project.
  Installed timers may keep their old unit names and invoke the renamed script
  with `--config`; the new default config filename is `deploy.toml`.
- For demo/smoke commands, set `AQ_STACK_PROJECT=aq-ms1`,
  `AQ_STACK_HOME="$HOME/.local/share/aq-ms1"`,
  `AQ_SERVER_IMAGE=agent-q-server:ms1`, `AQ_STACK_SERVICE_PROFILE=ms1`, and
  `AQ_STACK_ENVIRONMENT=aq-ms1-docker-local-claude` when preserving stored profiles.
  Keep the existing `AQ_STACK_COMPOSE_EXTRA`, ports and worker source path as needed.
  `AQ_STACK_*` replaces `AQ_MS1_*` in operator environment files; preserve the
  values. Explicit `AQ_SERVER_IMAGE` also preserves arbitrary digest references.
- `COMPOSE_PROJECT_NAME=aq-ms1 python3 scripts/repin-project.py ...` targets the
  existing containers and vault volume. `bind-project.py`, `add-task-ref-prefix.py`
  and `profiled.py` also use `COMPOSE_PROJECT_NAME`.
- `COMPOSE_PROJECT_NAME=aq-ms1 scripts/stats.sh /tmp/stack` samples that project.
  `AQ_STACK_HOME` or `AQ_STACK_NODE_PIDFILE` can select an existing worker pidfile.
- When repinning an existing admitted config, set
  `AQ_STACK_HELPER_ID=aq.ms1-host/aq-session-host` and
  `AQ_STACK_INVENTORY_ID=aq.scoped-material-presence-qualification/ms1`.
  These select existing identities without rewriting already admitted definitions.
- Fleet manager `prefix` accepts both `aq-supervisor-*` and
  `aq-ms1-supervisor-*`, so existing containers remain addressable.
  The profile platform text also accepts the old environment identity
  `aq-ms1-docker-local-claude` for configurations already stored on the host.

The standalone worker's `ms1-worker-deploy.py` script, `ms1-definitions` command
and `ms1_live` test filters
remain its public interfaces until its repository change is delivered. The
server must continue to call those exact names in the meantime. Vendored,
versioned dependencies retain their source bytes and integrity hashes. The
three dashboard search fixture cursors contain an incidental mixed-case token;
they are opaque protocol data, not deployment names.

## Remaining uses

[deployment-name-inventory.json](deployment-name-inventory.json) lists every
remaining case-insensitive occurrence by file and line, including retained
historical records, references to those records, compatibility code/tests,
versioned vendor sources and opaque cursors. It also lists matching filenames.
The inventory itself is excluded from its scan because its paths necessarily
repeat the names it records. Check it with:

```sh
python3 scripts/check-deployment-names.py
```

## Other repositories

Filing in other projects is not available under this attempt's scoped AQ grant
(`task.create.subtask` in this project's task subtree only). No cross-project
tickets have been filed by this attempt. The four requested tickets still need
to be filed in aq-worker, aq-dashboard, aq-git and aq-graph, labelled `drop-ms1`.
Each should carry the owner decision above, remove the token without a new
milestone name, retain dated historical records, remove `prev` from kept
version names while keeping a final date, and preserve configurable access to
the old host until the host migration. The worker ticket must coordinate the
CLI and test-filter interfaces called by this server's smoke scripts.
