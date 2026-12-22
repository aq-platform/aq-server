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
disposable upstream offline. A separate restore client under worker two's
current grant clones history using the runtime's Git, compares raw pointer
blobs including their final newline, and reads both versions through the
authorized workspaces object endpoint into fresh files. It compares their
length, raw bytes and independently computed SHA-256. This historical restore
client is not an additional native worker checkpoint or upload path.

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

## L9 criterion mapping and remaining coverage

The image commands above select `unpublished-lfs-checkpoint`. The existing
protected source-custody command is
`bash crates/aq-server/tests/check-child-source-custody.sh`. It runs named
ignored tests with the selected Git peer, Git and Git LFS and `--no-tests=fail`.
Do not describe its peer tests as native worker runs.

| L9 criterion | Tests and assertions | Evidence status |
| --- | --- | --- |
| 1. Unpublished intermediate bytes, authority and retained custody | New image case asserts the real missing-object list includes revision 2, accepted coverage has two objects, one receipt per import, exact raw pointers, unchanged upstream. Reuse `native_initial_grant::published::actual_git::lfs_assets::checkpoint::lfs_checkpoint_range_is_staged_verified_pushed_and_restored_offline` for corrupt/short/out-of-range uploads, generation and bundle authority refusals. | New image case pending protected CI; existing real-peer command is registered, not run in the coding sandbox. |
| 2. Process loss, replay, cold restoration | Three boundary matrix entries SIGKILL/restart the real server; assert SQL absence/durability, original import identity and one accepted ref transition. Baseline and fault entries check a cold native head plus a separate authorized historical restore client. | Full service runs pending protected CI. The local real proxy process and Unix channel fixtures pass; neither is a worker qualification. |
| 3. Shared consumers, interrupted uploads, secondary read-only asset and final backup | Reuse the real-peer checkpoint test above for interrupted uploads/replay and `native_initial_grant::published::actual_git::lfs_assets::lfs_backups_keep_exact_bytes_until_the_final_reference_across_restart` for two independent backup consumers and repeated cleanup. The image case adds `secondary_authority_checked` and `secondary_final_backup_restored`: real secondary workspace sharing, edit refusals, two backup pins, cache loss, repeated release, cleanup and restart. The ordinary native suite also runs `native_offers::git_grant::source_inventories::lfs_recovery::{read_only_secondary_asset_is_never_a_parent_edit,backup_custody_keeps_secondary_bytes_until_the_final_reference_expires}`; those are peer-double results. | Secondary image automation present; full service outcome pending CI. Local driver backup/negative tests are fixture results and do not qualify the service requirement. |
| 4. Cancellation, terminal reports, read-only sources, ordinary checkpoints | Reuse ordinary protected native tests: `lfs_checkpoints::{first_lfs_addition_on_a_plain_branch_and_ordinary_results,cancelled_attempts_cannot_checkpoint_or_acknowledge,read_only_sources_never_name_a_checkpoint_range}` and `lfs_recovery::terminal_results_follow_cancellation_ordinary_and_read_only_paths`, under `native_offers::git_grant::source_inventories`. X7's plain image selector remains unchanged. | Reuse recorded. The focused PostgreSQL 17 run passed 14 tests, including all four named cancellation/terminal/read-only/ordinary cases. These route/peer fixtures do not qualify the native image run. |
| 5. Required CI, exact identities, reproducible sanitized evidence | New `lfs-custody` matrix, `tests` aggregate, `ci-scope.py`, and `scripts/test-lfs-custody.py` selection/negative/cleanup checks. | CI integration present; hosted and merged-candidate outcomes pending. This is not evidence that all five criteria are met. |

No publication, PR or rollout coverage is included here. L11 can reuse the
scenario and event format without counting the above gaps as passes.

## Local evidence

The local `python3 scripts/test-lfs-custody.py --download-lfs` run exercises
the driver, a real disposable proxy process and a Unix checkpoint channel
backed by real Git 2.56.0 and Git LFS 3.8.1.
The selected Git LFS archive SHA-256 is
`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`;
its executable SHA-256 is
`8bf08ae98ff83773430ce8f45b9156dcf7699ee1de65ae4a388e746e9dd7597c`.
These are local fixture results. There is no Docker socket or Docker binary
in this coding sandbox, so no full image outcome is claimed here.

The selected worker is version `0.5.1` at `3ebb6195dfdad3dc28ed1b837798f93e3d0ee4e8`
(archive `80cf1aaed5497a1a014ae5e2bb6062e2e0464183ec690e8ed61132a729a90034`),
and the Git service is version `0.2.0` at `71a9f7bd3edf807403d548492361b75c4c70a89e`
(archive `711d850f9fd1b60f2f65351f369ca15dfeac2b8a27af5e245e28813bfc979225`).
The image evidence must supply actual runtime program and image digests;
source archive identities alone do not prove a tested runtime.

## Current integration and verification (2026-12-22)

AQ supplied main `e84368058d3ae7058cc7a52a00114b1ee732f8ff` in its prepared
merge. The CI conflict is resolved by retaining LFS custody and main's
`git-qualification` and `git-rollout` aggregate dependencies, and X7's
`--require-all` invocation. AQ recorded the resolved tree as
`380eadb2d9a79fa20bb4791e7e882b39bdcf8dc9`; a fresh task-ref fetch and
`merge-base --is-ancestor main requested/aq/7fd372a2-d030-5c0c-9f60-833e72cbe1e5`
returned 0. The earlier attempt's merge-record failure is superseded.

The final fetch advanced main to `c21d9e68e338033d69dc532e4b8d1eadf86c57f4`.
Its sandbox-container teardown retries and playbook-effect retention change
were merged cleanly, preserving both sides of the runtime fixture additions.
AQ recorded that merge as `7578208c6cd655e8337ddb415c4ae0129f1973b4`;
the same fresh-task-ref ancestry command returns 0 for this newer main.
No conflict paths remain. The post-merge driver counts below include main's
new teardown failure and retry tests.

The supplied task snapshot predates the owner's `f97cc75e5` and `a9650088e`
changes. Those exact two source changes were recovered from public revision
`a9650088e20ac277a2e5bc5b4e0bd496b7b03a2f`: each worker's isolated state has an
identity `workspace_bind_paths` mapping onto the sandbox daemon, and the driver
test checks both mappings. Their content is preserved in the AQ-recorded tree;
AQ must preserve the original owner commits when reconciling GitHub PR #1029.
No worker source or runtime pin was changed.

`python3 scripts/test-ci-scope.py` now runs the actual aggregate script with
successful full merge-group results and checks that failed, skipped, cancelled
or missing LFS, X7 and Git qualification results reject the run. All 7 tests
pass. `python3 scripts/test-lfs-custody.py --download-lfs` passes 25 tests;
`python3 scripts/test-handoff-smoke.py` passes 35; and
`python3 scripts/test-checkpoint-runtime.py` passes 32. Each has zero failures
and zero skips. Runtime input checks pass: `python3 scripts/checkpoint-runtime.py
inputs`, `python3 scripts/refresh-runtime-inputs.py stages --check` (no
regeneration), and `python3 scripts/check-worker-candidate.py`.
`CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target cargo fmt --all --check`
passes. `python3 scripts/migration_catalog.py` passes with 344 migrations;
main supplies 0343 and 0344 and this task adds none.
`python3 scripts/renumber-migrations.py --root /tmp/aq-integrate --base
origin/main --check` passes after the resolved temporary merge is committed:
zero new migrations and no renumbering. `python3 scripts/test-observation-parsers.py`
passes 15 tests (zero failures/skips), and `CARGO_HOME=/tmp/aq-cargo
CARGO_TARGET_DIR=/tmp/aq-target python3 scripts/check-test-targets.py` passes.

The focused Rust command passes 14 tests, with zero failures and zero ignored
(541 filtered out), on PostgreSQL `17.12 (Debian 17.12-1.pgdg12+1)`.
The first build took 12m 14s and the tests took 121.79s. These tests use
real private PostgreSQL state and peer doubles, not native-worker image runs.
All build output and downloaded dependencies are under `/tmp`.
The compiler and Cargo both report version `1.96.1`.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked -p aq-server --test it_native \
  native_offers::git_grant::source_inventories::lfs_ -- --nocapture \
  > /tmp/aq-lfs-rust-tests.log 2>&1
```

The initial Clippy run exits 0 with warnings denied using the same target and profile settings
(15m 49s reported, including the wait for the test build's Cargo lock):

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo clippy --locked -p aq-server --test it_native -- -D warnings \
  > /tmp/aq-lfs-clippy.log 2>&1
```

After merging final main `c21d9e68`, the same focused Rust command was rerun
with output `/tmp/aq-lfs-rust-tests-integrated.log`: 14 passed, zero failures,
zero ignored, 541 filtered out. The rebuild took 8m 10s and the tests took
70.74s on PostgreSQL 17.12. Post-merge formatting and all four affected
Python driver suites also pass with the counts above.
The same Clippy command also exits 0 after this merge, with output
`/tmp/aq-lfs-clippy-integrated.log` (11m 17s including the Cargo-lock wait).

The local image command `python3 scripts/lfs-custody-smoke.py --require-all
--evidence-dir /tmp/lfs-custody-preflight` exits 1 with the required explicit
missing-Docker and missing-sandbox-socket refusal; it executes no image case.

The public CI run `51040636228` on owner revision `a9650088e` is green, but its
four LFS image cases and X7 image job are skipped (pull-request selection).
That run does not qualify any native-worker process-loss case. AQ checks run
`run-000000000010a48e` was requested after recording the initial resolved tree.
After the final main merge, a new checks run `run-000000000010a595` was
requested against the recorded integrated source (`7578208c6`);
exact-candidate protected and merged-candidate image evidence remains required.
The actual runtime image/program digests are pending those image runs. Archive
pins and local fixture digests above must not substitute for them.
