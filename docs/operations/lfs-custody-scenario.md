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
| 1. Unpublished intermediate bytes, authority and retained custody | The image case asserts the real missing-object list includes revision 2, accepted coverage has two objects, one receipt per import, exact raw pointers, unchanged upstream. Reuse `native_initial_grant::published::actual_git::lfs_assets::checkpoint::lfs_checkpoint_range_is_staged_verified_pushed_and_restored_offline` for corrupt/short/out-of-range uploads, generation and bundle authority refusals. | Hosted run 51206079072 passed the range assertions before timing out on cold startup. The local real-peer selector passed. |
| 2. Process loss, replay, cold restoration | Three boundary matrix entries SIGKILL/restart the real server and assert SQL absence/durability, original import identity and one accepted ref transition. Baseline and fault entries check a cold native head plus a separate authorized historical restore client. | Hosted run 51206079072 passed the three replay checks. Cold restoration requires a rerun with the predecessor settlement fix. |
| 3. Shared consumers, interrupted uploads, secondary read-only asset and final backup | Reuse the real-peer checkpoint test above for interrupted uploads/replay and `native_initial_grant::published::actual_git::lfs_assets::lfs_backups_keep_exact_bytes_until_the_final_reference_across_restart` for two independent backup consumers and repeated cleanup. The image case adds `secondary_authority_checked` and `secondary_final_backup_restored`: real secondary workspace sharing, edit refusals, two backup pins, cache loss, repeated release, cleanup and restart. The ordinary native suite also runs `native_offers::git_grant::source_inventories::lfs_recovery::{read_only_secondary_asset_is_never_a_parent_edit,backup_custody_keeps_secondary_bytes_until_the_final_reference_expires}`; those are peer-double results. | Secondary image automation present; full service outcome pending CI. Local driver backup/negative tests are fixture results and do not qualify the service requirement. |
| 4. Cancellation, terminal reports, read-only sources, ordinary checkpoints | Reuse ordinary protected native tests: `lfs_checkpoints::{first_lfs_addition_on_a_plain_branch_and_ordinary_results,cancelled_attempts_cannot_checkpoint_or_acknowledge,read_only_sources_never_name_a_checkpoint_range}` and `lfs_recovery::terminal_results_follow_cancellation_ordinary_and_read_only_paths`, under `native_offers::git_grant::source_inventories`. X7's plain image selector remains unchanged. | The full source-inventory module passed 37 tests on PostgreSQL 17.12, including the four named cases. |
| 5. Required CI, exact identities, reproducible sanitized evidence | `lfs-custody` matrix, `tests` aggregate, `ci-scope.py`, and `scripts/test-lfs-custody.py` selection/negative/cleanup checks. | Run 51206079072 recorded all four runtime identities and successful teardown. Hosted verification of the repaired scenario and merged candidate is pending. |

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

These runs selected worker version `0.5.1` at `3ebb6195dfdad3dc28ed1b837798f93e3d0ee4e8`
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

## PR selection repair (2026-12-22, follow-up attempt)

The prepared merge includes main `1c2999fd853adab165074bc8fee235b35c864dc2`.
Its workflow conflict is resolved with both main's child-pin replay driver
checks and the LFS custody driver checks retained. The owner-provided
`workspace_bind_paths` mapping and its two-worker assertion remain intact.
AQ recorded the resolved tree as `93ea2e961d46ebe3f8d8152458d2f90d98309526`.
After a fresh main and task-ref fetch, the following command exits 0:

```sh
git -c safe.directory=/aq/git-source --git-dir=/aq/git-source \
  merge-base --is-ancestor main \
  requested/aq/7fd372a2-d030-5c0c-9f60-833e72cbe1e5
```

The missing PR coverage was caused by `github.event_name != 'pull_request'`
on the LFS matrix and an aggregate that expected all image jobs to be skipped
on PRs. Full-scope PRs now select all four LFS boundaries, and the aggregate
requires their success. Other image jobs retain their existing selection.
Documentation-only and domain-only PRs still skip this matrix. No scope
classifier change is needed: the workflow and scenario script paths already
classify as full coverage.

`test_lfs_matrix_is_selected_for_full_pull_requests` evaluates the actual
workflow condition across four event types, four scopes and both image flags.
`test_aggregate_requires_lfs_matrix_and_main_qualification_results` executes
the actual aggregate for PR selections and rejects failed, cancelled, skipped
or absent required LFS results. Before the repair, `python3
scripts/test-ci-scope.py` ran 8 tests and failed with 10 subtest failures;
afterward all 8 pass, with zero failures or skips.

Local checks in this attempt:

- `python3 scripts/test-lfs-custody.py --download-lfs`: 25 passed, zero
  failures/skips, including the real Unix channel fixture, local Git 2.56.0
  and Git LFS 3.8.1 (executable digest unchanged from above).
- `python3 scripts/test-handoff-smoke.py`: 35 passed, zero failures/skips.
- `python3 scripts/test-checkpoint-runtime.py`: 32 passed, zero failures/skips.
- `python3 scripts/test-child-pin-replay.py`: 9 passed, zero failures/skips;
  its printed missing-fixture failure is an asserted negative case.
- `PYTHONPATH=/tmp/aq-python python3 scripts/check-workflow-keys.py`: passed.
  PyYAML 6.0.3 was extracted under `/tmp` from its public source archive after
  checking its PyPI SHA-256; the sandbox has neither pip nor ensurepip.
- `CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target cargo fmt --all
  --check`: passed. The initial invocation without `CARGO_HOME` failed because
  this sandbox has no `HOME`; the explicit cache path fixes the invocation.
- `CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target python3
  scripts/check-test-targets.py`: passed.
- `python3 scripts/checkpoint-runtime.py inputs`, `python3
  scripts/refresh-runtime-inputs.py stages --check`, and `python3
  scripts/check-worker-candidate.py`: passed with unchanged pins.
- `python3 scripts/migration_catalog.py`: passed, 344 migrations; none added.
- `python3 scripts/lfs-custody-smoke.py --require-all --evidence-dir
  /tmp/lfs-custody-preflight`: exits 1, explicitly refusing missing Docker
  and `AQ_SANDBOX_SOCKET`. No image case ran locally.

The earlier AQ run `run-000000000010a595` reports `completed/passed`; that
summary supplies no runtime artifacts and does not qualify the current head.
AQ checks run `run-000000000010a8ac` was started for `93ea2e961` through the
agent channel's `playbook.run.start` command (the sandbox has no `aq` CLI).
Native-worker outcomes and actual image/program digests remain unverified
until the selected hosted matrix runs, including on the merged candidate.

Public GitHub CI run `51137905195` on `93ea2e961` confirms all four
`LFS checkpoint custody` jobs are `in_progress`, each in the actual
`Unpublished checkpoint, process loss and cold head restore` step
(observed 2026-12-22 18:41 UTC through the public jobs API). This proves
selection on a PR; it does not yet prove a successful scenario.

The current integrated PostgreSQL command below exits 0: 14 passed, zero
failed, zero ignored, 544 filtered out, 111.63s test runtime after a 13m 54s
cold build. PostgreSQL reports `17.12 (Debian 17.12-1.pgdg12+1)`.
This reruns every named cancellation/terminal/read-only/ordinary reuse case
in the mapping above. As before, these are database and peer-double tests,
not native-worker process-loss qualification.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked -p aq-server --test it_native \
  native_offers::git_grant::source_inventories::lfs_ -- --nocapture \
  > /tmp/aq-lfs-rust-tests-current.log 2>&1
```

Clippy also exits 0 with warnings denied (18m 10s reported, including its
wait for the test build's Cargo lock):

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo clippy --locked -p aq-server --test it_native -- -D warnings \
  > /tmp/aq-lfs-clippy-current.log 2>&1
```

A second authorized main fetch still returns `1c2999fd8`, and the ancestry
check still exits 0. There are no unresolved conflict paths or new migrations.

## First selected hosted run: confirmed source response gap

Run `51137905195` actually selected the four PR jobs. Its baseline,
`git-accepted`, and `receipt-recorded` artifacts report one failed case each:
`timed out after 600s waiting for the grant-backed native attempt`. No crash
boundary was reached. The first worker log records the earlier cause:
`failed at preparation: authenticated LFS manifest transfer failed`, then
`worker_declined`. Later poll 409s are subsequent failures, not evidence that
no offer was ever issued. Each downloaded artifact records successful stack
teardown and zero remaining fixture processes.

The public `lfs-custody-git-accepted` artifact is `17584185487` (117693 bytes),
from PR head `93ea2e961` and GitHub's tested merge revision
`262c3a857b757a6ccd09ac42797cf3b1cb91e907`. The baseline artifact is
`17582762999`; the receipt-recorded artifact is `17584270522`.
These are failure evidence, not successful custody qualification.

The pinned worker's `crates/aq-node-git/src/transport/lfs.rs::Remote::lfs_call`
requires `aq-source-api-version: 1` and `Cache-Control: no-store` on every
successful source exchange response. `LfsTransport::fetch` wraps a refusal of
that policy as the manifest-transfer failure above. The server's manifest
response supplied `Cache-Control` but omitted the version; object reads did
too, and checkpoint responses lacked the common source response policy.

The server now applies that policy to the LFS manifest, object, bundle staging,
object upload and negotiation routes, including their application refusals.
Ordinary Git routes and all existing authority checks are unchanged. Neither
worker code nor pins change. The regression
`native_offers::git_grant::source_inventories::lfs_reads_negotiate_the_pinned_worker_response_policy`
checks actual authorized manifest and object replies. Shared route helpers
also assert the policy on the existing checkpoint and refusal cases. Before
the fix, this command exits 101: zero passed, one failed, zero ignored, with
`no entry found for key "aq-source-api-version"`:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked -p aq-server --test it_native \
  native_offers::git_grant::source_inventories::lfs_reads_negotiate_the_pinned_worker_response_policy \
  -- --exact --nocapture > /tmp/aq-lfs-response-before.log 2>&1
```

The failed Git-accepted run nevertheless supplies actual runtime identities
for reproducing that failure (SHA-256):

| Runtime | Digest |
| --- | --- |
| checkpoint-runtime image | `69843fd7bd9c77bd96077082834887cac82c9e5f8af3e8627c1a463b019a2e53` |
| handoff-template image | `0e03d9b0cc5206efe3969e3b838d887929f2b996ef15680e649768bc7fa2d692` |
| server/Git-service image | `c41c2b780233e2223348cd7f06e80746103591617a7a0ff1831170986902e085` |
| aq-worker 0.5.1 | `b26fe44d27236fad5ea33321a2dab4875ab1ddd28dd2635eca1d2dd788cfa0d0` |
| aq-git 0.2.0 | `4940df401044675c922f58d16db4ea933a87d18270da5d727caf51715cf18f92` |
| aq-session-host | `bdf6b6170abf6572c09197b3f7277c26a0ef6c8d70308c5afb26332014c3ef61` |
| aq-agent | `7a40e95721537754cc2c1a00bba261e22b01e540f443f64f2974cf32514de750` |
| Git 2.56.0 | `7c0d4454dd24953ae608b461312b0db1c021644df3c074262b147d7ab0327241` |
| Git LFS 3.8.1 | `8bf08ae98ff83773430ce8f45b9156dcf7699ee1de65ae4a388e746e9dd7597c` |

Successful scenarios with the response fix and merged-candidate CI remain
required. The table identifies tested bytes without claiming that the failed
preparation proved process interruption or cold restoration.

AQ recorded the response fix and regression as
`8bd59fceb0acbae5793c0c3331563266f3e27228`. A fresh task-ref fetch confirms
that revision, and a subsequent main fetch still returns `1c2999fd8`.
Checks run `run-000000000010aa6b` completed with `outcome: limit` and null
output. It did not produce a hosted validation of the fix; PR #1029 still
pointed to `93ea2e961` when checked. The supervisor request to arrange
corrected-revision CI was queued as message
`6df2ea54-cab6-4064-ba6c-153dd230c4d4` (operation
`b7b61950-b0ff-4108-8dc3-6ad84a857694`). This requires AQ publication/checks,
not a product decision or credentials in the sandbox.

The fourth original job, `pre-acceptance`, also finished failed, with the same
600s preparation wait; its artifact is `17584126381`. Thus the original image
matrix has zero successful cases, four failed cases, and zero skipped cases.
All four artifacts record stack teardown done and zero remaining fixture
processes. Runtime digests from that run are failure reproduction identities.

The first broad post-fix module run reached the new read regression
successfully but finished 36 passed, one failed, zero ignored: the shared
checkpoint test helper also sends ordinary workspace discovery, on which it
incorrectly asserted the LFS-only policy. The helper now checks only paths
containing `/workspaces/lfs/`, matching the scope of the server fix.
Clippy with `-D warnings` exits 0 after this correction (9m 33s including the
build-lock wait), using the same environment and target flags as above, with
output `/tmp/aq-lfs-response-clippy.log`.

Final local verification after narrowing the assertion passes the complete
source-inventory module: 37 passed, zero failed, zero ignored, 522 filtered
out, 143.98s test runtime. This includes the new response-policy regression,
writable-sibling isolation, manifest/object authority checks, staged uploads,
all 14 LFS reuse cases, and ordinary source scheduling/returned checkouts.
PostgreSQL remains `17.12 (Debian 17.12-1.pgdg12+1)`.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked -p aq-server --test it_native \
  native_offers::git_grant::source_inventories:: -- --nocapture \
  > /tmp/aq-lfs-response-final.log 2>&1
```

Final formatting and workflow duplicate-key checks pass. No new migration or
runtime pin was introduced. The remaining acceptance gap is successful real
native-worker image outcomes on the corrected revision and merged candidate.
The existing native database tests and driver fixtures do not replace those
results. AQ must publish the final retained tree, including the helper scope
correction, and run the four required image boundaries; the checks playbook's
`limit` outcome prevents that validation from this session.

## Hosted run 51148853118

The selected PR matrix on head `27889c638cced8c4e111adcadb945ccdf3e65127`
tested merge revision `51b792b74e43cb5bf61846973c86a083e9ae00ee`.
All four cases failed before checkpointing and all four completed teardown with
zero remaining fixture processes. The artifacts contain the exact case commands,
program digests and per-job image identities.

| Boundary | Artifact | First observed failure |
| --- | --- | --- |
| `none` | `17586779271` | Prepare refused after its availability observation aged 33.758 s |
| `pre-acceptance` | `17588705599` | Prepare refused after 35.608 s |
| `git-accepted` | `17587576724` | Preparation issued a grant, then the worker refused result-channel initialization |
| `receipt-recorded` | `17589000296` | Prepare refused after 35.333 s |

For the three preparation refusals, compare `logs/profiled-lfs-observe.log` with
the first `/profiled-v2/prepare` refusal in `logs/node-worker-one.log` and the
matching `phase_execution/current.rs:377` debug entry in the server log. The
fixture selection policy accepts availability observations up to 30 s old.
The LFS override disabled the periodic availability observation when it disabled
upstream Git synchronization. The LFS driver now refreshes the disposable
availability observation every 15 s during its existing polls and retries a
refusal on the next poll. Both Git upstreams can stay offline. The
`test_availability_refresh_continues_with_upstream_offline` regression checks
the command, cadence and retry with a synthetic clock.

The `git-accepted` artifact's first worker reserved 1,048,596 bytes of LFS
cache capacity, then reported `result original execution/source association`.
The pinned worker's result channel initialized its scope with the total disk
reservation (base plus LFS), and its journal validated that scope against the
base reservation. The worker repository already fixed this comparison in
`0ff3f4ccb0db47b691bc034146fa67b04370262f`; its regression extends
`lfs_capacity_reservation_survives_restart_without_becoming_authority`.
The server package now uses the first protected merge containing that fix,
`4202926a713e2e1fc6b579e317b33a08ea593485` (worker 0.5.1), with archive SHA-256
`96f0df41f7df3465c7d538be07374e4e06d381d252dd47daf2c4c615108b2171`.
The worker lockfile, journal format, execution protocol and central Git pins
are unchanged. The runtime archive is a straight upstream rebuild input.

```sh
python3 scripts/refresh-runtime-inputs.py --git /opt/git/bin/git worker \
  --revision 4202926a713e2e1fc6b579e317b33a08ea593485 \
  --protected-check https://github.com/aq-platform/aq-worker/actions/runs/51090978904 \
  --protected-check https://github.com/aq-platform/aq-worker/actions/runs/51090978867
```

Upstream worker runs 51090978904 and 51090978867 succeeded on that merge,
including the tests, packaged native Git workspaces and worker image jobs.
The L9c exchange and candidate source hashes, M8r hydration source hash and M9a
pin transport source hash match the preceding archive. The worker and central
Git pins also match.
The server's four image cases still require a successful run with the new
package to prove L9 custody and cold recovery.

The driver now uses the existing trusted Git historical read protocol for both
retained versions. A registered peer's worker object route explicitly refuses
objects outside that checkout's manifest. The retained receipt and the
successor grant must name the same repository and checkout. The restore then
reads both exact historical commits under the import's retention handle.
`test_historical_read_uses_exact_revision_under_import_handle` checks the
request and refuses changed repository, generation or revision in the reply.

On the prepared AQ tree with main `96205a9ac324cbc52d30836c4798808e8998b834`,
`python3 scripts/test-lfs-custody.py --download-lfs` passed 27 tests with zero
failures or skips. It uses Git 2.56.0 and Git LFS 3.8.1 for the Unix channel
fixture. `python3 scripts/test-handoff-smoke.py` passed 35,
`python3 scripts/test-checkpoint-runtime.py` passed 32, and
`python3 scripts/test-ci-scope.py` passed 8, all with zero failures or skips.
`python3 scripts/test-observation-parsers.py` passed 15.
`python3 scripts/refresh-runtime-inputs.py --git /opt/git/bin/git verify`
reproduced the pinned worker, aq-git, and Git LFS archive digests.

The local image preflight refused because Docker and `AQ_SANDBOX_SOCKET` were
unavailable. AQ checks runs `run-000000000010b534` and `run-000000000010b5f0`
completed with `outcome: limit` and null output. The supervisor received a
request to arrange protected CI on the delivered head and merged candidate (message
`fbaf78e3-a60b-4600-8f15-2c97c41bdaff`).

The source-inventory selector completed with 37 passed, zero failed, zero
ignored and 522 filtered out on PostgreSQL 17.12 (Debian 17.12-1.pgdg12+1).
It includes the cancellation, terminal, read-only and ordinary cases mapped
above, plus the worker response-policy regression. It uses database and
peer fixtures.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=3 \
  CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked -p aq-server --test it_native \
  native_offers::git_grant::source_inventories:: -- --nocapture
```

The local real-peer selector on the same PostgreSQL version completed with
3 passed, zero failed, zero ignored and 556 filtered out. It ran
`lfs_checkpoint_range_is_staged_verified_pushed_and_restored_offline`,
`lfs_asset_reaches_node_exactly_offline_and_refuses_wrong_scope` and
`lfs_backups_keep_exact_bytes_until_the_final_reference_across_restart`.
These are the L9a/L9b selectors reused by the protected
`crates/aq-server/tests/check-child-source-custody.sh` run. The local run used
default server features. It proves the Git peer and custody contracts with a
disposable peer process and simulated worker requests.

The peer was built with
`cargo build --locked --release -p aq-git-cli --manifest-path /tmp/aq-lfs-peer/source/Cargo.toml --target-dir /tmp/aq-lfs-peer/git-target`
from the checksum-verified aq-git archive at
`71a9f7bd3edf807403d548492361b75c4c70a89e`. The local program digests were
`8bfbaf66c7b99b7720f7707e82ca5bf4a3d6d6c56cce84038420b412b10ce44c`
for aq-git 0.2.0,
`19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1`
for Git 2.56.0, and
`8bf08ae98ff83773430ce8f45b9156dcf7699ee1de65ae4a388e746e9dd7597c`
for Git LFS 3.8.1.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export AQ_TEST_GIT_EXECUTABLE=/tmp/aq-lfs-peer/runtime/git
export AQ_TEST_GIT_CANDIDATE=/tmp/aq-lfs-peer/git-target/release/aq-git
export AQ_TEST_GIT_CANDIDATE_SHA256=8bfbaf66c7b99b7720f7707e82ca5bf4a3d6d6c56cce84038420b412b10ce44c
cargo test --locked -p aq-server --test it_native \
  native_initial_grant::published::actual_git::lfs_assets:: -- --ignored --nocapture
cargo clippy --locked -p aq-server --test it_native -- -D warnings
```

Clippy, `cargo fmt --all --check`, `python3 scripts/check-test-targets.py`
and `python3 scripts/migration_catalog.py` passed. The migration catalog has
344 entries. AQ's final authorized main fetch still returned
`96205a9ac324cbc52d30836c4798808e8998b834`, an ancestor of the prepared tree.

## Hosted run 51206079072 and the cold-worker repair (2026-12-23)

The PR matrix tested merge revision `aaa72174f5707e0d1966b4716fc29c335cdc3488`
from head `7c2b2af5806775176af6292b50781f95afca67ef`. All four cases negotiated
the two objects, verified the reverted intermediate pointer and accepted one
task-ref transition. Each SIGKILL case replayed the same import operation to
one durable custody receipt. The Git peer's candidate acceptance preceded the
SQL receipt in the `git-accepted` case. The HTTP ref update occurred after
custody was recorded. All cases timed out before worker two's first grant.
Teardown finished with zero remaining fixture processes in all four jobs.
[Hosted matrix](https://github.com/aq-platform/aq-server/actions/runs/51206079072).

| Boundary passed to `scripts/lfs-custody-smoke.py --require-all --crash-point` | Artifact ID | SQL custody receipts at process loss | SQL custody receipts after replay |
| --- | --- | --- | --- |
| `none` | `17612892642` | No interruption | 1 |
| `pre-acceptance` | `17614020886` | 0 | 1 |
| `git-accepted` | `17611409782` | 0 | 1 |
| `receipt-recorded` | `17612689120` | 1 | 1 |

Each artifact records its exact image IDs, source hashes, commands and program
digests. Across the four jobs, worker `0.5.1+4202926a713e2e1fc6b579e317b33a08ea593485`
had executable SHA-256 `7a9fffd8a2cb9bdc42d288d08c7cffe1d41118480c4b041349711a25fde63f79`.
The `aq-git` 0.2.0 executable was
`4940df401044675c922f58d16db4ea933a87d18270da5d727caf51715cf18f92`, Git 2.56.0 was
`7c0d4454dd24953ae608b461312b0db1c021644df3c074262b147d7ab0327241`, and Git LFS
3.8.1 was `8bf08ae98ff83773430ce8f45b9156dcf7699ee1de65ae4a388e746e9dd7597c`.

| Boundary | Server and Git service image SHA-256 | Checkpoint runtime image SHA-256 | Sandbox template image SHA-256 |
| --- | --- | --- | --- |
| `none` | `6c55326d1a7105db822d34ccbdc387cb4628aed84bfe50cb01f9ef91cd69453f` | `4020b512a6017107aa918f322a7c0adac00d988192828ec1a3b4671cd32bd21d` | `5c3d811c6886f4e8393478d70c36cef5588456cf129580f27f9a093af4cb4816` |
| `pre-acceptance` | `a8e7ebb93a4a9da8549a8b268c78a9cd60226881974fa4500b4d9558a3725812` | `1a22fd936de983fd3ed918f3d0f11d317ca00fb073e7d314cfe3f8a8c7c6cb87` | `e0026049c1b7b351b057a5ec634ab128a6cd07396cbab464a993b0633ed51aba` |
| `git-accepted` | `43cca65438ddcb351b6d379e87c9ec2320f36a5659a85dad9678d5a19c5b4cd8` | `953176430fd4d20b511eb3fd08d2669e2fd0d7f678442fd08dac205c5649e841` | `d8e0f50ef1baef553eed81cb65ff59ae9bedae17e656ece7c56b0edace541733` |
| `receipt-recorded` | `e75fcdb068213178a6e4a753076502359acdb04b6e208bd9e6a3a8e75238038d` | `6550a00c17e988e8be63e2035016f027412ec63d9643995ef56fa1136b42aeb0` | `7f56ac878057749d1a196369bafdb0b60c5ae88be84f1ae29a5f9ced0b003792` |

All four server logs repeatedly report `slot_still_held` for the predecessor.
The prior driver stopped worker one immediately after reading the handoff and
pushed result from SQL. The pinned worker clears `finishing_attempt` after its
local slot finishes and sends its next machine report. The stopped-attempt
sweep needs a fresh report before the normal settlement can unblock a
replacement. Its 30-minute overdue fallback exceeds the scenario's launch
deadline. The driver now waits for the settlement and records its effects,
retention and slot evidence. Cold startup timeouts also include inventory and
admission diagnostics for the selected worker.

`python3 scripts/test-lfs-custody.py --download-lfs` independently passed 28
tests, including `test_handoff_keeps_predecessor_online_until_stopped_settlement`.
The resolved AQ merge includes main `9170deea2d40001e827030b104e6429af4a9b61d`
and retains worker `4202926a`, which already includes main's merge-checkpoint pin
`377bdb59`. A new hosted matrix must verify cold native restoration and the
secondary backup, followed by the same checks on the merged candidate.

On the resolved tree, `cargo test --locked -p aq-server --test it_native
native_offers::git_grant::source_inventories:: -- --nocapture` passed 37 tests
with 0 failed, 0 ignored and 528 filtered out on PostgreSQL 17.12. The same test
binary, selected with `native_offers::node_slots::stopped_settlement:: --nocapture`,
passed 4 tests with 0 failed, 0 ignored and 561 filtered out. In particular,
`a_freed_slot_settles_the_stopped_attempt_within_one_pass_and_retry_replaces_it`
verifies the exact settlement gate the driver now waits for.

`python3 scripts/test-worker-merge-checkpoint.py` passed all 196 tests on the
resolved worker pin. It ran 40 agent-channel tests with `environment-try`,
26 without it, and 130 node-Git tests with `environment-try`. The official
worker and Git candidate checks and the generated Docker stages check passed.

The first concurrent real-peer run hit assignment expiry. A serial rerun
passed the checkpoint and backup cases, and the read case returned 403 on
its final healthy read after testing missing and damaged objects. The peer
fixture now keeps the controlled AQ clock established by preparation. The
disposable Git peer still uses wall time. The three real-peer selectors named
above then passed with 0 failed, 0 ignored and 562 filtered out in 21.11 s on
PostgreSQL 17.12. Rebuilding aq-git from the verified archive reproduced the
local executable digest listed above.

```sh
cargo test --locked -p aq-server --test it_native \
  native_initial_grant::published::actual_git::lfs_assets:: \
  -- --ignored --nocapture --test-threads=1
```

`cargo fmt --all --check`, `cargo clippy --locked -p aq-server --test it_native
-- -D warnings`, `python3 scripts/check-test-targets.py` and `python3
scripts/migration_catalog.py` passed. The catalog contains 344 migrations.

Public `main` advanced to `fa80e1ec94a738a7d250a31a631fc57e478788d3` with a
change to `docs/investigations/supervisor-latency.md`. The AQ fetch socket
was unavailable, so the delivered worktree uses AQ's resolved `9170deea2`
merge. AQ still needs to integrate the newer revision and run the hosted matrix.
