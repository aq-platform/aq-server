# aq-playbooks 7e1d8b9: stored playbook compatibility and integration

Task 4908cf54 ("Verify stored playbook compatibility and integrate the
protected runner revision"). Synthetic fixtures and a disposable store only.
Live retention data, project bindings, catalog promotions and running
playbook admissions were not touched. Nothing was rolled out.

## Source revisions

| | |
| --- | --- |
| AQ Server base | main `b541e2a83fb5e48c0a696700d6f508075207e09e` |
| Previous runner | aq-playbooks `c6c3f18ea913ebb030301c0844f082af7be38d70`, archive sha256 `07e8720abd20c38ca85c4df00ca13721bb9650c7ba61e353e09652f4a6832297` (re-created byte for byte from upstream with the pin's archive list) |
| New runner | aq-playbooks protected main `7e1d8b9fc24a813926269e4a60693b8efae324e2` (94 commits after c6c3f18) |
| Tree | `vendor/aq-playbooks-7e1d8b9/` (464 files) |
| Archive | `vendor/aq-playbooks-source-0.2.0-7e1d8b9.tar`, sha256 `bbe116533db35f3d1df112f6a4c1f76eee0969b7e03869cf3cfef86005c4316b`: `git archive --format=tar 7e1d8b9… Cargo.toml Cargo.lock crates scripts contracts skills/aq-playbook-author docs/implementation/current-catalog-inspection-design.md docs/specs/0003-live-state-only.md docs/implementation/0003-live-state-only.md docs/implementation/0004-playbook-authoring.md docs/aq-host-integration.md` (the same list as c6c3f18) |
| Pin | `vendor/aq-playbooks-source-0.2.0-7e1d8b9.json`, checked by `scripts/check-playbook-source.py` |
| Crate versions | all 0.2.0, unchanged, so the pin carries the commit in its name (as for e7df379) |

The c6c3f18 tree, pin and archive are removed (one engine tree, as after
the e10183d4b integration). The separately vendored host catalogs
(`vendor/aq-host-catalog-*`, 1.0.0 to 2.10.0) are untouched; the new source
still carries the `contracts/aq-host-2.0.0` to `2.4.0` data that the
authoring tests read, and adds 2.5.0 to 2.9.0. `Cargo.lock` did not change
(`--locked` resolves). No aq-server code or migration changed: only the
vendored paths in four manifests, two `include_str!` paths, two test paths and
`Dockerfile.supervisor-host`.

## What changed in the engine that matters here

- No engine SQL migration (`crates/aq-playbooks-postgres/migrations` is
  identical, 0001 to 0007), so the namespace schema does not move.
- Persisted State: `retention.artifact_installs`,
  `retention.artifact_activations` (serde default, skipped when empty) and
  `retention.policy.artifact_keep` (default 4). The runner and postgres
  crates of c6c3f18 do not deny unknown fields, so c6c3f18 decodes a State
  7e1d8b9 wrote and drops those fields when it writes.
- Automatic artifact disposal (upstream 917948b): an install, a binding
  change, a policy change or a commit that removes runs/events disposes of
  installed artifacts nothing references (bindings, live runs and their
  dependencies, accepted events' destinations, pinned catalog revisions),
  except the rollback window: the newest `artifact_keep` activated
  artifacts of each source. Artifacts an older engine installed rank by the
  newest catalog revision that bound them. c6c3f18 disposed of nothing on
  its own (aq-server never calls `collect_garbage`).

## Compatibility proof

`docs/evidence/playbook-runner-7e1d8b9/run.sh` builds one probe
(`probe.rs`, written against the `aq-playbook-host` API that aq-server embeds)
twice: with this tree's `aq-playbook-host` on the c6c3f18 archive (the
current deployment) and on `vendor/aq-playbooks-7e1d8b9`. The host source is
the same in both (the integration does not change it). It runs four phases
on one protected PostgreSQL namespace (encrypted snapshot, key id `probe`):

1. **seed (c6c3f18)**: six activations of one source (v1..v6); live runs
   waiting on v2 and v5 (pinned before later activations) and on v6, one of
   them a keyed admission; a run blocked on a reconcilable command whose
   dispatch answered Unknown; an accepted trigger event not fanned out; an
   accepted signal not yet delivered.
2. **advance (7e1d8b9)**: asserts all of that is present before open,
   then: the keyed admission answers a duplicate with the original receipt;
   the pending event fans out (1 admitted); reconcile completes the blocked
   operation (1 reconciled); waits receive their signals; v7 is installed and
   activated. The run on v2 stays live and keeps v2 although v2 is outside
   the window; v4, v5, v6 stay (window); re-activating the previous v6
   succeeds. v1 and v3 are disposed of, and re-activating v1 answers
   `NotFound` (see the finding below). It leaves a live run on v7 and an
   accepted unfanned event.
3. **rollback (c6c3f18)**: the deployment rollback path. The previous
   binary opens the namespace 7e1d8b9 wrote, fans out the pending event,
   finishes the carried runs (v2, v7), installs and activates v8 and runs new
   work to completion.
4. **reupgrade (7e1d8b9)**: opens what c6c3f18 wrote back, activates v6,
   runs new work to completion and disposes of v2 and v4 now that nothing
   holds them.

Every phase asserts the protection: plaintext snapshot column NULL, key id
unchanged, a wrong key refused. A negative control (the advance phase built
on c6c3f18) fails on the disposal assertion, so the probe tells the two
revisions apart. Outputs of the passing run: `docs/evidence/playbook-runner-7e1d8b9/results/`.

Command (disposable PostgreSQL 15.19 on 127.0.0.1:55432, empty database):

```sh
AQ_PLAYBOOK_TEST_DATABASE_URL="host=127.0.0.1 port=55432 user=postgres dbname=aq_pb_upgrade_probe" \
  sh docs/evidence/playbook-runner-7e1d8b9/run.sh <c6c3f18 archive> /tmp/probe-out
# passed: seed (old) / advance (new) / rollback (old) / reupgrade (new)
```

The supported deployment rollback (`ms1-deploy.py`) restores the database
backup only when the server's state format moved. This integration adds no
aq-server migration, so a rollback starts the previous image against the
namespace the new runner wrote: phase 3 is that path.

## Finding: catalog rollback deeper than the window

`aq-playbook-domain::artifacts::rollback` (the dashboard and
`POST /api/playbooks/bindings/{id}/rollback`, also the `playbook.activation.rollback` action) pops the
ledger's activation stack and activates the target digest without
installing it again; the ledger keeps digests, not bytes. With 7e1d8b9 a
digest more than `artifact_keep` (4) activations back in one source has been
disposed of, so the 4th consecutive rollback after five or more
activations answers `NotFound` instead of activating. Reproducer: phase 2
(`activate_deep_v1`). The authoring rollback
(`aq-playbook-authoring::complete::rollback`) is not affected: it installs
the saved artifact before activating it.

Resolved by task c0918eeb: the binding rollback now installs a disposed
target again from bytes the ledger keeps for every recorded stack entry
(see `docs/implementation/D9.md`, "Rollback artifacts"). Original note:

Prerequisite before activating this runner where deep binding rollbacks
matter: either the binding rollback re-installs the target (the artifact
bytes must then be kept by the server), or `artifact_keep` is made
configurable through `[playbooks.engine_retention]` and set above the
deepest rollback the operator needs, or the limit is accepted and documented
for operators. None of these is part of this change.

## Builds and tests

Run in the task sandbox on 2026-12-06, `CARGO_TARGET_DIR` under `/tmp`,
disposable PostgreSQL 15.19 on 127.0.0.1:55432.

| Command | Result |
| --- | --- |
| `python3 scripts/check-playbook-source.py` | `exact aq-playbooks 7e1d8b9…: 464 files verified` |
| `cargo check --workspace --all-targets --locked` | ok, no warnings |
| `cargo fmt --all --check` | ok |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | ok |
| `AQ_PLAYBOOK_TEST_DATABASE_URL=… cargo test --locked -p aq-playbook-host -- --include-ignored` | 31 passed (including the protected PostgreSQL test) |
| `DATABASE_URL=… cargo test --locked -p aq-server --test it_playbook` | 313 passed, 0 failed, 8 ignored |
| `cargo build --locked --profile ci-image -p aq-server -p aq-supervisor-host --bins` | ok |
| `cargo build --locked --release --manifest-path vendor/aq-playbooks-7e1d8b9/Cargo.toml --target-dir <tmp> -p aq-playbooks-cli --bin aq-playbooks` (the `Dockerfile.supervisor-host` step) | ok |
| `docs/evidence/playbook-runner-7e1d8b9/run.sh` | four phases passed; negative control failed as expected |

Not run here: the Docker image builds themselves, the release profile of
aq-server/aq-supervisor-host, clippy feature variants, nextest shards and the other
aq-server test binaries and feature-on runs (CI runs them).

## Identifying the embedded runner

- The image's `org.opencontainers.image.revision` (and
  `aq-server readiness`'s `source_revision`) names the aq-server commit; in
  that tree `vendor/aq-playbooks-source-*.json` `source_revision` names the
  runner (`7e1d8b9fc24a813926269e4a60693b8efae324e2`), and
  `python3 scripts/check-playbook-source.py` proves the vendored files.
- On the binary itself, the vendored source path is embedded:
  `strings aq-server | grep -o 'vendor/aq-playbooks-[0-9a-f]\{7\}' | sort -u`
  prints `vendor/aq-playbooks-7e1d8b9` (c6c3f18 before); checked on the
  ci-image aq-server binary. aq-supervisor-host does not link the runner;
  its image ships the `aq-playbooks` CLI, which is built inside the vendored
  workspace and carries only relative paths, so it is identified by the image
  revision and the pin.
