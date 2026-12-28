# Git LFS and direct child mounts: staged rollout, monitoring and rollback

Git workspaces X9. This runbook turns on Git LFS and direct child mounts
(submodules) one stage at a time for one exact candidate. It covers the
monitoring signals, how to roll back without losing work, and how to restore
and clean up afterwards. `scripts/git-rollout.py` automates the decisions and
the drill. CI runs the fixture driver tests and runs each case separately
against the two-worker image stack.

No new global launch gate exists. Each stage is enabled through mechanisms
that already exist: worker releases that advertise a capability, aq-git
repository feature profiles, and project child mappings. Ordinary work is never
gated.

## What is real and what is synthetic

| Source | Mode | Counts for rollout |
| --- | --- | --- |
| X8 report `<report-dir>/sha256-<hex>.json` with `mode: trusted` and the exact candidate digest | real | Yes. Only `pass` passes. |
| X8 report with `mode: fixture` (the CI fixture run) | synthetic | Never. `gate` lists it under `synthetic`. |
| `git-rollout.py drill --backend fixture` | synthetic (`mode: fixture`) | Never. It exercises the procedure and the driver. |
| `git-rollout.py drill --backend images` | real (`mode: real`, `backend: images`) | Evidence for the server and worker images in the drill. The X8 gate still requires trusted qualification for the candidate. |
| `handoff-smoke` evidence with `backend: images` (X7 two-worker job) | real for that image build | Only as telemetry in `summary`. |
| `/api/platform/diagnostics` from a running server | real | Only as telemetry in `summary`. |

A Linux fixture never stands in for Docker Desktop or GitHub. Live evidence
that has not been gathered yet appears under `pending_external` in the gate
output and stays pending until X8's scheduled recheck or a change to its
prerequisites passes it.

## Stages and their evidence

`gate` decides each stage from the candidate's own trusted report:

```sh
python3 scripts/git-rollout.py gate --candidate sha256:<64 hex> --commit <40 hex> \
    --report-dir <X8 report dir> [--require lfs ...]
```

| Order | Stage | Worker capabilities | Qualification stages (all must be `pass`) | Enabled by |
| --- | --- | --- | --- | --- |
| 1 | `ordinary` | none | none | always on |
| 2 | `lfs` (private LFS project) | `lfs_v1` | `pinned_logo`, `private_publication` | aq-git repository registered with `feature_profile` `lfs_v1` (not `no_attributes_v1`) |
| 3 | `single_child` | `submodule_v1` | `submodule_checkpoint` | `POST /api/projects/{parent}/submodules` (one mapping; check with `/submodules/check`) |
| 4 | `six_children` | `submodule_v1` | `submodule_checkpoint`, `six_pins` | six mappings to six distinct child projects |
| 5 | `mixed` | `lfs_v1`, `submodule_v1` | all four above | a parent with a child mapping whose child repository has `lfs_v1`; the child asset needs both capabilities and the child's own current grant |
| - | `docker_desktop` | `lfs_v1`, `submodule_v1` | `docker_desktop_copyback` | feature work on Docker Desktop workers only; Linux workers never wait on it |

Decisions: `enable` (every stage it needs passed), `pending` (some stage is
pending or was never checked) or `blocked` (some stage failed). Exit codes are
`0`, `1` when a `--require`d stage is not `enable`, and `2` when the input is
refused. These inputs are refused, and none of them is ever read as a pass:

- A report whose `candidate.digest` differs from the requested digest, even if
  it was copied under this candidate's file name. This is a replay, whether of
  a real or a synthetic report.
- A report whose `candidate.commit` differs from `--commit`.
- A report with an unknown `schema`, `mode` or stage, or a stage status other
  than `pass`, `fail` or `pending`.
- A candidate that is not an immutable `sha256:` digest.

## Staged enablement procedure

Every step is reversible. No step needs a draft gate or a human review task.

1. **Back up before the upgrade.** See [Upgrade backup](#upgrade-backup). The
   upgrade is refused until a backup that covers both the database and the
   sources has been verified.
2. **Readers first.** Roll the worker release that advertises `lfs_v1` and
   `submodule_v1` onto at least one worker per environment, using the existing
   worker pin and release path in [git-runtime-pins.md](git-runtime-pins.md).
   Check that each worker reports ready and lists the capabilities in its
   registration. Do not issue grants before then. The drill refuses
   `enable` while no online worker advertises the stage's capabilities.
3. **Ordinary repositories.** These need nothing. Confirm that ordinary tasks
   keep starting on every worker, old releases included.
4. **For each stage in order,** run `gate --require <stage>`. When it exits
   `0`, apply the stage's "Enabled by" change to one project, let one task
   finish and publish, then widen the change. When it exits `1`, leave the
   stage off. Its tasks wait with a named reason (see Signals), and every other
   stage and all ordinary work continue.
5. **Docker Desktop** workers take feature work only after `docker_desktop`
   is `enable` for this candidate.

## Signals and diagnosis

Every recoverable wait names the affected source, its cause, the responsible
service, the next action and the last change. AQ rechecks it on the existing
change notifications (a worker registers or changes capabilities, a grant or
mapping changes, a project revision changes, a server restart) and on a
bounded schedule: after 1 h, then doubling up to 24 h, for at most 12 checks.
A change notification still triggers a recheck after the 12th check. Only the
failed operation is retried, with the current authority. No retry spends a
task attempt or resets a budget. An escalation is sent once for each source,
cause and state. An unchanged recheck sends no new escalation, and an
unanswered message never pauses work.

| Signal (server) | Cause | Responsible | Next action |
| --- | --- | --- | --- |
| Task wait `Workspace preparation requires lfs_v1 version 1 …` (`capability_wait` in `profiled_execution/git_grant/workspaces/extensions.rs`) | No compatible worker | worker runtime and environment qualification | Register a worker whose qualified runtime advertises the capability. Ordinary work stays eligible. |
| `task_offer_refusals` code `submodule_source` | A child mapping or child grant is missing | project child mappings | Fix the mapping. The refusal is cleared when the mapping changes. |
| `submodule_unauthorized`, `submodule_revision_unavailable`, `submodule_pin_pending`, … (`workspaces/submodules.rs`) | The child's grant or pin | child project binding | As the code names it |
| `/api/platform/diagnostics` → `delivery_dispatch.lfs_publication_waits[]` with `repository_id`, `cause`, `responsible_service: aq-git`, `next_action`, `last_change_at_ms`, `next_check_at_ms` | LFS publication waiting (`lfs_remote_denied`, `lfs_credentials_unavailable`, `lfs_grant_revoked`, `lfs_object_unavailable`, …) | aq-git | `next_action`. Publication resumes on its own. |
| X8 `pending_external` (`missing_grant`, `missing_installation`, `docker_desktop_absent`, …) | Live evidence not available yet | the qualification environment | Install the App, grant the repository or provide the Desktop runner. Only that stage stays pending. |

The drill's fixture plane uses the same shapes. Its hold record carries
`source`, `cause`, `responsible_service`, `next_action`, `last_change_at_ms`,
`checks` and `next_check_at_ms`.

## Evidence summary

`summary` builds one table from telemetry that already exists. Each row is
marked `real` or `synthetic`:

```sh
python3 scripts/git-rollout.py summary \
    --qualification-report <report-dir>/sha256-<hex>.json \
    --handoff-evidence <two-worker evidence>/evidence.json \
    --diagnostics diagnostics.json \
    --drill-evidence <drill evidence>/evidence.json
```

The metrics are `storage_bytes`, `cache_reuse` (hits and misses),
`transfer_bytes`, `peak_memory_kib`, `recovery_latency_ms`, `waits` (count,
oldest and causes) and `failed_handoffs`. Fetch the diagnostics document from
`GET /api/platform/diagnostics` with an owner token. The summary only reads
documents and never calls the server.

### Protected fixture regression (PR #1081)

The `git rollout drill (fixtures)` check in run `51400342088`, job
`158818072408`, omitted `cache_reuse` because its summary test ignored the
cold-restore drill's exit status. On base `337ffda13`, the test with an explicit
outcome assertion reproduced the failure using Git 2.56.1 and the workflow's
`CARGO_TERM_COLOR=always CARGO_INCREMENTAL=0` environment: cold restore failed
with `FileNotFoundError` for `workers/worker-two/ordinary.git/objects/maintenance.lock`
before recording any measurements. The earlier all-cases test passed.

Git maintenance can remove a file between the storage scan's type check and
its second stat. The rollout driver now uses one `lstat`, skips vanished files,
and still excludes symlinks. `python3 -W error::ResourceWarning
scripts/test-git-rollout.py Storage -v` deterministically removes the lock before
and after the stat; both cases fail with the former storage helper and pass
with the fix. The summary test checks the drill's exit status and case outcome
before asserting the full metric set and real/synthetic separation.

## Rollback

Rollback stops new feature assignments. Everything that existing work needs to
finish or be restored stays in place:

1. Stop new grants for the stage. Roll the affected workers back to the
   previous worker release, whose registration lacks the capability (see
   git-runtime-pins.md, "Repeat build and rollback"), and/or set the repository's feature
   profile back. Feature tasks that have not started then wait with
   `capability_wait`. They are not failed and spend no attempt.
2. **Keep these:**
   - the central aq-git pin. Its readers serve retained sources, because
     aq-git keeps every operation of the previous pin; see
     [source-retention.md](../source-retention.md).
   - retention handles and backup references.
   - worker caches.
   - delivery operations that are already running.
   - child mappings. Do **not** delete a mapping (`DELETE
     /api/projects/{parent}/submodules/{mapping}`) to roll back, because it
     revokes the workspace sources of tasks that use it.
3. In-flight checkpoints stay restorable on any worker that still advertises
   the capability. The existing two-worker handoff resumes them from central
   custody; see [two-worker-recovery.md](two-worker-recovery.md).
4. To restore the stage, apply the change again. Waiting tasks are picked up
   on the change notification.

## Upgrade backup

The updater captures LFS source references while the installed server is in
maintenance. It uses the server operations behind
`POST /api/source-retention/lfs-backups` and
`POST /api/source-retention/lfs-backups/{backup}/restore` to retain and verify
the current receipts, including unpublished checkpoints and read-only and
pinned-child sources. The UUID in the dump name identifies those references.

A PostgreSQL snapshot check requires a verified reference for every live
receipt in the dump. If custody is unavailable or a new live receipt arrived
during capture, the updater abandons the upgrade before replacing the server.
Retry the update when custody is available. An updater-managed dump retains
its LFS references until the updater discards it.

Restoring the dump restores its reference rows automatically. Keep the
installation's central aq-git storage available to serve the referenced
objects. To inspect a restored backup, call the owner restore route with the
UUID from the dump name.

## Restore and final-consumer cleanup

- **Cold restore.** A worker with an empty cache, with the original worker
  and the upstream both offline, restores from central custody alone. It
  verifies the unpublished intermediate asset, the reverted tip and the exact
  child commit A with its files. Corrupt central bytes fail the restore and
  name the object.
- **Cleanup order.** Release ordinary task consumers first, then let cache
  pressure and the release sweep run. The sweep deletes bytes only after the
  last reference to them is gone: the task's own receipts, other live
  consumers and every unexpired backup reference.
- **Final backup expiry** releases only bytes that no other live consumer
  reaches. Exercise it only against disposable fixtures. The drill refuses to
  sweep a directory without its fixture marker, or a source outside the
  fixture.
- Release a backup early with
  `POST /api/source-retention/lfs-backups/{backup}/release`.

## Supported scope

Supported: ordinary repositories; one private LFS project; one direct child;
six distinct direct children; one mixed checkout (an LFS parent and a child
with an LFS asset); Docker Desktop copy-back once qualified.

Not supported: arbitrary historical browsing, custom LFS protocols or locks,
extra hosts, recursive children, the same child repository mounted twice, and
unmanaged dependencies.

## Drill

```sh
python3 scripts/test-git-rollout.py -v        # hermetic tests, negative paths included
python3 scripts/git-rollout.py drill --list
python3 scripts/git-rollout.py drill --evidence-dir /tmp/rollout [--case NAME] \
    [--candidate sha256:… --report-dir R]     # records the real gate next to drill overrides
```

| Case | Shows |
| --- | --- |
| `upgrade-backup-restore` | The upgrade is refused on a dump-only backup. A verified database-and-source backup comes first. Ordinary work continues across the upgrade. The in-flight LFS checkpoint resumes on the other worker with the same bytes. |
| `staged-rollout` | Grants are refused until capable readers exist. Then ordinary, LFS, a single child, six children and mixed run in order. Feature work goes only to capable Linux workers and never to Docker Desktop before its stage. Ordinary work runs throughout. |
| `missing-access` | An incompatible worker or a missing grant holds only that task, with the five fields. The recheck is bounded (12 checks, 1 h doubling to 24 h). Unchanged escalations are deduplicated. A restart and a project revision both trigger a recheck. Pickup costs one attempt and leaves the budget untouched. A publication that loses access retries only that operation. |
| `rollback-keeps-readers` | Rollback holds new feature tasks without spending attempts. Ordinary work, caches, handoff of the in-flight checkpoint and delivery all continue. Re-enabling the stage picks the held task up. |
| `cold-restore` | After release, cache pressure and the sweep, with the upstream and worker one offline, a cold worker verifies the intermediate asset, the reverted tip and exact child A with its files and asset. Corruption is named. A negative control without backup references loses the intermediate asset. |
| `final-backup-expiry` | The early expiry removes nothing. The final expiry removes only the bytes no live consumer reaches. The other consumer still restores. A sweep without the fixture marker is refused. |

The tests also mutate the driver (backups without source references, a sweep
that ignores live consumers, a rollback that drops readers, escalation on
every recheck) and check that the matching drill cases fail.

The server rules this drill models are covered by Rust tests that run in the
`tests` shards:

- `lfs_recovery::backup_custody_keeps_secondary_bytes_until_the_final_reference_expires`
- `lfs_recovery::second_worker_reads_both_retained_revisions_with_first_worker_and_upstream_offline`
- `scheduler_matrix::unchanged_wait_is_recorded_once_unrelated_work_runs_and_restored_support_resumes_once`,
  `restored_capabilities_and_space_resume_the_same_task_once` and
  `lost_capability_event_and_server_restart_recover_to_one_assignment`
  (`source_inventories/scheduler_matrix.rs`)
- `source_retention::child_pins::parent_restore_requires_exact_child_receipt_and_asset_after_restart`,
  which needs the protected aq-git and is `#[ignore]` in CI

## Image drill

```sh
python3 scripts/git-rollout.py drill --backend images --case cold-restore --evidence-dir /tmp/rollout-live
```

The full image command with `--case staged-rollout` runs every stage on one
stack. To stay within 15 minutes per job, hosted CI requires all three parts
on separate stacks. `staged-readers` covers ordinary work and the LFS hold
until a capable reader starts. `staged-pins` moves from one to six children.
`staged-mixed` verifies the LFS parent and child together. Each name works
with `--backend images --case`.

Hosted CI loads the worker, server and Graph images from the LFS custody build
jobs. Each case gets its own PostgreSQL database and two enrolled workers, and
uploads its evidence under `git-rollout-<case>`. For the upgrade and cold
restore cases, set `AQ_ROLLOUT_UPDATER` to the executable built with
`cargo build --locked -p aq-updater --features test-verifier`. The updater
verifies a manifest signed with a disposable key and installs the image
served by the local registry. The cold restore reinstates the database dump
before starting a worker with empty
caches and with the original worker and upstream offline.

The image drill uses worker registrations, actual grants and checkpoints,
child mapping changes, a server restart, and the server's backup expiry
sweep. The fixture suite also exercises accelerated retry schedules and
injected fault cases. Live GitHub App access and Docker Desktop qualification
still come from X8's trusted environment.
