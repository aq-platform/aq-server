# Unpublished LFS custody scenario (L9e)

`scripts/lfs-custody-smoke.py` is the pre-publication sibling of X7's plain
`scripts/handoff-smoke --case checkpoint-handoff`. Its evidence schema is
`lfs-custody/v1` in `backend_identities.scenario`. It uses X7's disposable
PostgreSQL, Graph, server, trusted Git service, deterministic agent and two
separately enrolled native worker services. It does not publish LFS to an
external remote or change a live environment. X7's plain case remains separate.

The base has ordinary files and a fixture selector, with no tracked asset.
The agent writes `design/.gitattributes` and `design/brand logo.bin` with
`bytes(range(256)) * 4096`, records through its real attempt channel, appends
`b'revision 2'`, records, restores the original bytes in another commit, and
records again. An unchanged retry must return the same commit. The agent
never writes a pointer or uploads an object: the pinned worker owns cleaning,
staging, exchange and publication to its internal task ref.

The sibling explicitly enables delivery enrollment and `node_git`, using the
runtime's Git and separate repository directories for each service. It qualifies
its generated runtime and harness for `lfs_v1` before computing definition
hashes; the ordinary X7 generator is unchanged. The pinned worker still
independently probes the installed runtime before advertising that capability. It queries
`delivery_git_grants` and `delivery_pushed_results`; X7's managed source-transfer
queries cannot prove this path. A grant-backed successor starts from the task
ref's saved lease, rather than X7's managed `successor_base` candidate.

The secondary asset is a distinct generated repository and project. Its tracked
pointer is seeded using L9a’s real `workspace.checkpoint` fixture and a local
checkout cache. This bootstrap is confined to the secondary source. A supported
workspace request grants read access to the parent task. Under the cold
successor’s active writable primary grant, the scenario refuses
a checkpoint range on the read-only secondary. Its authorized offline read
checks raw Git pointer bytes, content length and independent SHA-256. The exact
secondary-object refusal on the parent upload route reuses the named real-peer
checkpoint test; a retired predecessor’s expired grant is not used to claim
that scope check.

After recovery, two owner backups retain the secondary inventory. The scenario
checks capture replay, distinct Git handles, removes both worker Git caches and
native stores, keeps the secondary upstream offline, and releases all other source
handles through Git. Releasing the first backup twice waits for the normal
server cleanup loop’s durable handle release; the second must restore across a
clean Git service restart with only its backup handles active. Every backup
registers cleanup before capture, including failure paths. No SQL or clock is
mutated to force collection. Secondary backup restores assert the repository,
binding generation, exact Git revision and object identity together.

The cold native worker materializes its head with worker one stopped and the
disposable upstream offline. The driver waits for the predecessor's stopped
attempt to have quiescent effects and retained source before stopping worker
one's service. This gives the worker time to finish its slot and report that
state to the server. A separate restore client clones history under
worker two's current grant using the runtime's Git and compares raw pointer
blobs including their final newline. It uses the import receipt's Git retention
handle to request each exact historical revision from the trusted disposable
peer, following the real-peer L9b fixture. It writes the verified bytes into
fresh files in worker two's store and compares the length, raw bytes and
independently computed SHA-256. The worker workspace object route serves the
checkout's manifest. The reverted intermediate object requires its own exact
revision under the retention handle.

## Reproduce

Local driver/negative tests need Python, Git and curl. The optional real LFS
channel fixture requires an explicitly selected Git LFS binary; the CI command
downloads the public manifest-pinned archive into a temporary directory and
verifies its SHA-256 before extracting that one executable:

```sh
python3 scripts/test-lfs-custody.py --download-lfs
python3 scripts/test-handoff-smoke.py
python3 scripts/test-checkpoint-runtime.py
python3 scripts/test-ci-scope.py
```

The protected `lfs-custody` job runs the following command with each value of
`boundary`: `none`, `pre-acceptance`, `git-accepted`, `receipt-recorded`.
It requires the existing dedicated rootless sandbox daemon; it is not runnable
in a coding sandbox without Docker. Missing tools or fixtures, empty/partial
required selection, assertions or teardown failure fail the job. The required
`tests` aggregate and `ci-scope.py` include all four matrix entries.

```sh
scripts/ci-sandbox-socket
AQ_HANDOFF_EVIDENCE_DIR=/tmp/lfs-custody \
  python3 scripts/lfs-custody-smoke.py --require-all --crash-point "$boundary"
```

In CI the `lfs-custody-images` job builds the worker, server and Graph images
once (`python3 scripts/handoff_stack.py <group> <directory>`). Each boundary
loads them through `AQ_HANDOFF_IMAGES_DIR` and refuses an image built from
another revision or profile, or whose loaded ID differs from the built one.
Without that variable the scenario builds its own images.

Two disposable proxies coordinate actual boundaries. One forwards the server's
Git HTTP Unix socket; one forwards the worker HTTP origin. The controller waits
for a matched request or an accepted reply, reads the durable SQL state, sends
SIGKILL to the disposable server, discards the held response, and restarts the
server with retained volumes. There are no server hooks, production failure
switches or sleeps guessing when to crash. Normal readiness polling is bounded.
The same operation must replay to one custody receipt and one accepted task-ref
transition. Evidence distinguishes no receipt before acceptance from an import
already accepted by Git, and from a SQL receipt persisted before response.
Compose teardown removes the sidecar, services and volumes; X7 removes native
services, templates and sandboxes; the driver also reaps its local proxy.
Active agents receive an owner stop before their services end. A final Linux
process check reaps any remaining fixture Git/session guards identified by
their private executable or argument paths, and fails if descendants remain.
It does not select processes by program name.

Evidence includes the original command including boundary selection, pinned
source and archive identities, actual image/program digests from X7's runtime
verification, scenario source hashes, SQL range/import identities, sanitized
boundary events, exact accepted ref update, raw pointer assertions and restored
lengths/digests. Headers carrying credentials and arbitrary bodies never enter
the boundary event log. An artifact is required even on failure.

## L9 criterion mapping

The image commands above select `unpublished-lfs-checkpoint`. The existing
protected source-custody command is
`bash crates/aq-server/tests/check-child-source-custody.sh`. It runs named
ignored tests with the selected Git peer, Git and Git LFS and `--no-tests=fail`.
Do not describe its peer tests as native worker runs.

| L9 criterion | Tests and assertions |
| --- | --- |
| 1. Unpublished intermediate bytes, authority and retained custody | The image case asserts the real missing-object list includes revision 2, accepted coverage has two objects, one receipt per import, exact raw pointers, unchanged upstream. Reuse `native_initial_grant::published::actual_git::lfs_assets::checkpoint::lfs_checkpoint_range_is_staged_verified_pushed_and_restored_offline` for corrupt/short/out-of-range uploads, generation and bundle authority refusals. |
| 2. Process loss, replay, cold restoration | Three boundary matrix entries SIGKILL/restart the real server and assert SQL absence/durability, original import identity and one accepted ref transition. Baseline and fault entries check a cold native head plus a separate authorized historical restore client. |
| 3. Shared consumers, interrupted uploads, secondary read-only asset and final backup | Reuse the real-peer checkpoint test above for interrupted uploads/replay and `native_initial_grant::published::actual_git::lfs_assets::lfs_backups_keep_exact_bytes_until_the_final_reference_across_restart` for two independent backup consumers and repeated cleanup. The image case adds `secondary_authority_checked` and `secondary_final_backup_restored`: real secondary workspace sharing, edit refusals, two backup pins, cache loss, repeated release, cleanup and restart. The ordinary native suite also runs `native_offers::git_grant::source_inventories::lfs_recovery::{read_only_secondary_asset_is_never_a_parent_edit,backup_custody_keeps_secondary_bytes_until_the_final_reference_expires}`; those are peer-double results. |
| 4. Cancellation, terminal reports, read-only sources, ordinary checkpoints | Reuse ordinary protected native tests: `lfs_checkpoints::{first_lfs_addition_on_a_plain_branch_and_ordinary_results,cancelled_attempts_cannot_checkpoint_or_acknowledge,read_only_sources_never_name_a_checkpoint_range}` and `lfs_recovery::terminal_results_follow_cancellation_ordinary_and_read_only_paths`, under `native_offers::git_grant::source_inventories`. X7's plain image selector remains unchanged. |
| 5. Required CI, exact identities, reproducible sanitized evidence | `lfs-custody` matrix, `tests` aggregate, `ci-scope.py`, and `scripts/test-lfs-custody.py` selection/negative/cleanup checks. |

No publication, PR or rollout coverage is included here. L11 can reuse the
scenario and event format without counting the above gaps as passes.

## Evidence

All four `unpublished-lfs-checkpoint` jobs and the `tests` aggregate passed
on merge candidate `350fa2a688b9ffe04349fb5493cd5483e91fa029`, which became
`main`. The same run passed the protected real-peer selectors in
`check-child-source-custody.sh`, the default native suite, and X7's plain
two-worker recovery. [Merge-queue run 51290670705](https://github.com/aq-platform/aq-server/actions/runs/51290670705)

Each artifact's `evidence.json` records the command, runtime image and program
digests, SQL identities, boundary events and teardown result. The SHA-256
values below identify the artifact archives. GitHub requires sign-in to
download them during the seven-day retention window.

| Boundary | Artifact archive SHA-256 | Evidence |
| --- | --- | --- |
| `none` | `1587cec75e6e55883eee9a4596c279d6edc80bcf4b04a6c25d76d941c0528da5` | [Baseline](https://github.com/aq-platform/aq-server/actions/runs/51290670705/artifacts/17644944733) |
| `pre-acceptance` | `3a5f112ce3f3957c4cbb04e384fc57dab18ada78611a4280d8006bab6fe9bea1` | [Before Git acceptance](https://github.com/aq-platform/aq-server/actions/runs/51290670705/artifacts/17645838513) |
| `git-accepted` | `b18e57a86ed7690f2194654cad577f0037e15ee0151ef23589004ba8cab3a111` | [After Git acceptance](https://github.com/aq-platform/aq-server/actions/runs/51290670705/artifacts/17646757429) |
| `receipt-recorded` | `c6b9850b5322a7d38512876e2c4ff4cc3b8f16856d8d2477ba1256f4fc75c29d` | [After SQL receipt](https://github.com/aq-platform/aq-server/actions/runs/51290670705/artifacts/17646872634) |

## Faults this scenario found

- The worker refuses a source exchange response without
  `aq-source-api-version: 1` and `Cache-Control: no-store`. Every LFS route
  answers with both, refusals included.
- A delivery grant records an accepted `lfs_checkpoint_imports` row and no
  source transfer. A successor's lease takes its retention handle from either.
- The worker checks out a leased task ref at the lease, not at the grant's
  original base (aq-worker #372).
- A stopped attempt settles only after the worker's next machine report, so
  the driver keeps worker one's service up until then.
- Provider availability observations expire after 30 s, so the driver keeps
  refreshing them while both Git upstreams are offline.
