# Retained recovery qualification on supplied main, PostgreSQL 17

Task `e2f7ae48-1829-546b-abfa-098512aa16b0`, 2026-12-20. This is a new
qualification; the earlier retained results and evidence have not been rewritten.
The marketplace owner checkpoint remains open. Only disposable local repositories,
PostgreSQL databases and Git processes are used. No production ref, service,
credential, task, PR, claim or checkpoint is changed by these tests.

## Supplied integration and candidate

AQ supplied retained head `3aebc46de269f1cd9bc39ab4cdadaaad6274c325` and merged
main `8fdd024233acf1ebe2227b46b4bbff065ec081ef` at startup. Prepared commit
`4152c02f3cccc4854a3226a3c184e17ef3f1dd34`, tree
`16e129b27318792abba3c5fe84d5070745c67e4e`, has those two parents.
`git -c safe.directory=/aq/git-source --git-dir=/aq/git-source merge-base --is-ancestor main prepared`
exited 0. AQ reported a clean merge and listed no conflict paths. The frozen
history cannot establish a newer live main; AQ owns any later integration and
publication. No task-branch merge or production push was performed; test pushes
addressed only disposable local bare repositories.

The read-only history was inspected in a disposable clone, without fetching a
live remote or merging a temporary branch back into the managed task:

```sh
git -c safe.directory=/aq/git-source clone --no-local /aq/git-source /tmp/verifier
git -C /tmp/verifier checkout -q origin/prepared
```

AQ recorded the final qualification code as
`fc4e3bbd2dd001da585a590b065b9c44bc02be46` through the authorized workspace
commit endpoint. That is the exact code candidate for the final serial checks
below, based on the prepared main integration above. The provenance record pins
each of the four changed Rust files by SHA-256. Subsequent changes only add the
check output and this report. There are no production Rust, dependency-pin,
state-format or migration changes in this qualification.

## Executable provenance

The requested aq-git source is the immutable GitHub archive for
`32a40c7f6248b39480af78af90a96a7d46327f02`. Download and build:

```sh
curl -fL https://github.com/aq-platform/aq-git/archive/32a40c7f6248b39480af78af90a96a7d46327f02.tar.gz -o /tmp/aq-git-32a40c7.tar.gz
tar -xzf /tmp/aq-git-32a40c7.tar.gz -C /tmp
cd /tmp/aq-git-32a40c7f6248b39480af78af90a96a7d46327f02
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-git-target CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS=4
cargo build --locked -p aq-git-cli
```

Download, extraction and build exited 0. Archive SHA-256:
`8a319d626133722fcae7db3c157f2413fa348dce7f7a1e58aa26af289bc8e378`.
Built executable `/tmp/aq-git-target/debug/aq-git` SHA-256:
`4dc9e1985215366b93c877e6b75574593e748214b3d661abe4741cb8384b057b`.
The [provenance record](evidence/retained-recovery-pg17-composed/provenance.json)
includes Git 2.56.0, Rust/Cargo 1.96.1, PostgreSQL
`17.12 (Debian 17.12-1.pgdg12+1)`, executable digests and build directories.

The installed `/opt/aq/bin/aq-git` is the older `e75f7b4…` source recorded in
`/opt/aq/pins.json`, SHA-256
`3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2`.
It was not used for qualification or replaced. The server checkout's vendor pin
is separately `71a9f7bd3edf807403d548492361b75c4c70a89e`; this report's explicit
32a40c7 executable override is not a deployment or vendor-pin change.

## Reproducible environment and direct contract

From `/aq/work`, all Rust commands below use:

```sh
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS=1
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export PYTHONPYCACHEPREFIX=/tmp/aq-pycache
export AQ_TEST_GIT_CANDIDATE=/tmp/aq-git-target/debug/aq-git
export AQ_TEST_GIT_CANDIDATE_SHA256=4dc9e1985215366b93c877e6b75574593e748214b3d661abe4741cb8384b057b
export AQ_TEST_GIT_EXECUTABLE=/usr/local/bin/git
export AQ_TEST_GIT_EXECUTABLE_SHA256=19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1
```

The supplied `DATABASE_URL`/`PG*` environment points only to this attempt's
native loopback PostgreSQL. Build output and downloaded sources stay under `/tmp`.
The inherited environment's `CARGO_INCREMENTAL=0` was replaced with `1` before
building, in accordance with AGENTS.md. The first two cargo invocations lacked
`CARGO_HOME` while `HOME` was absent and exited 2 before building; setting the
explicit cache directory above corrected that setup error.

`python3 docs/implementation/evidence/retained-recovery-pg17-composed/retain-contract.py`
exited 0: **2 passed, 0 failed**. The
[complete direct trace](evidence/retained-recovery-pg17-composed/direct-contract.txt)
records live `repo.retain_ref` capability advertisement, central binding,
operation IDs and full responses. Distinct operations return the same head and
live handle with an increased result timestamp. Replaying the original operation
returns its identical canonical original result bytes and a separate current status with
`replayed=true`, `current=true` and the newer timestamp. These are direct Git
contract observations, not supervisor recovery or settlement evidence.

The first server build with line-table debug information exited 101 when the
6 GiB sandbox cgroup killed rustc (SIGKILL; `oom_kill=1`), before any selected
Rust test ran. The [failure receipt](evidence/retained-recovery-pg17-composed/initial-build-oom.txt)
is retained. Duplicate queued test builds with those same settings were
interrupted (exit 130) after that failure, not because they were slow. Server
tests are retried with one build job and debug information disabled as above;
incremental compilation remains enabled. No test assertion or source is changed
for the resource retry.

## Composition boundaries

The new opt-in `native_offers::retained_real_git` module uses the existing
synthetic-worker fixture. Its worker preparation, host stop, provider availability
and checkpoint-transfer SQL receipts are simulated. Their handles point to real
Git workspace checkpoints. There is no physical worker/model launch claim.

The first composed execution failed before recovery (0 passed, 2 failed): one
synthetic start reported expired execution authority and one acceptance was
refused. The [initial trace](evidence/retained-recovery-pg17-composed/initial-worker-clock.txt)
is retained. The fixture now keeps acceptance/start/stop at the native offer's
clock, as its existing `prepare_request` helper does, and restores wall time
before source admission/recovery and explicit publication/CI calls. This simulates
worker claims, not a worker permit-renewal qualification; it changes no production
freshness limit. The new fixture also waits for an actual socket connection before
its first Git RPC, preserving the retained reproduction's readiness check.

The source admission owner, producer, supervisor authentication and `task.retry`,
retained-input preparation (`local_integration::prepare`, including real
`diff.patch` reads), attempt binding, CI receipt owner and fast-forward publication
owner are production paths. The test does not insert a retained plan, integration
attempt binding, publication outcome or settlement. The remote is a private local
bare repository. Graph is simulated. The native fixture handles task reads and
owner actions;
a local completion peer adds version compare-and-set and an immutable replay
receipt at the completion boundary. The server validates that receipt through
its normal settlement owner. The test counts one Graph completion and one
confirmed SQL settlement; it never inserts a settlement or releases a claim by
SQL to make that assertion pass.

The other fixture corrections are retained as distinct evidence: the owner
command initially returned 503 without the Graph mutation actor configured by
`holds::owner_actions`; reusing the original saved branch was correctly refused
as non-fast-forward, so recovery now uses its own branch; and the base native
Graph peer did not complete a task, leaving real publication at
`graph_completion_receipt_pending` until the completion peer above was added.
These are fixture changes outside retained-input creation, admission and Git
publication. Their initial logs are retained in the evidence directory, rather
than represented as server defects or passing executions.

One execution alongside a competing Clippy build also returned HTTP 409 from
native polling with no durable source refusal. The
[trace](evidence/retained-recovery-pg17-composed/initial-poll-load.txt) is retained.
The cause of those poll refusals remains unclassified; server owners can
investigate that poll-refusal path separately. The final qualification runs
serially, with refusal-location tracing enabled, and does not retry a terminal
409 or loosen the source or worker protocol. Passing the serial scenario does
not establish robustness under concurrent build load.

Current main automatically reapplies a retained result after an unrelated target
move. The clean case therefore installs a temporary rejecting pre-receive hook
in its disposable remote to produce a real definitive publication refusal before
requesting supervisor recovery; the hook is removed before recovery. The conflict
case changes the same line on remote main. This differs from the older component
fixture's directly inserted unpublished settlement.

## Final serial results

Every command below ran on code commit
`fc4e3bbd2dd001da585a590b065b9c44bc02be46` with the explicit environment
above. All commands exited 0. Each linked output retains the selected test
names, passed/failed/ignored counts and filtered counts. Repeated development
runs and the earlier fixture failures do not inflate the final counts.

| Exact command | Final outcome / output |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support auto_settlement56::local_integration:: -- --nocapture` | [5 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/component-sql.txt) |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::real_git:: -- --ignored --nocapture` | [2 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/real-entry.txt) |
| `cargo test -p aq-server --test it_native --locked --features recovery-test-support native_initial_grant::published::actual_git::unchanged_main_refreshes_at_completion_and_publishes_an_offer -- --ignored --nocapture` | [1 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/real-offer.txt) |
| `cargo test -p aq-server --test it_native --locked --features recovery-test-support native_offers::retained_real_git:: -- --ignored --nocapture` | [2 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/composed.txt) |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::named_main_follows_remote_pushes_through_synced_retained_heads -- --nocapture` | [1 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/component-source.txt) |
| `cargo test -p aq-delivery --lib --locked local_integration:: -- --nocapture` | [2 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/component-git.txt) |
| `cargo test -p aq-server --test it_native --locked --features recovery-test-support native_offers::ancestry::unpublished_fast_forward_sibling_race_can_retry_fresh_without_recreating_task -- --nocapture` | [1 passed, 0 failed, 0 ignored](evidence/retained-recovery-pg17-composed/sibling-regression.txt) |
| `cargo fmt --all --check` | [formatting clean](evidence/retained-recovery-pg17-composed/fmt.txt) |
| `python3 scripts/check-test-targets.py` | [all integration entry points have Cargo targets](evidence/retained-recovery-pg17-composed/targets.txt) |
| `python3 scripts/migration_catalog.py` | [334 contiguous migrations](evidence/retained-recovery-pg17-composed/migrations.txt) |
| `python3 scripts/renumber-migrations.py --root /tmp/verifier --base origin/main --check` | [0 new migrations; follows supplied main through 0334](evidence/retained-recovery-pg17-composed/renumber.txt) |
| `CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only cargo clippy -p aq-server --locked --features recovery-test-support --test it_native --test it_profiled -- -D warnings` | [Exit 0, warnings denied](evidence/retained-recovery-pg17-composed/clippy.txt). The debug-profile overrides reuse the earlier Clippy metadata cache; runtime tests use debug=0. |

There are **14 distinct Rust tests: 14 passed, 0 failed, 0 ignored** in
the final serial run. These comprise 3 retained real-source/offer tests, 2 new
composed supervisor tests and 9 component/regression tests. The direct Python
contract probe separately has 2 passed contract assertions. The new real-Git
tests are opt-in and were explicitly selected with `--ignored`; a default suite
alone does not exercise them.

All 334 migration SQL files are byte-identical to `/aq/main`, including migration
`0217_retained_local_integrations.sql`. The renumbering check runs in the
supplied-history clone checked out at `prepared`, whose migrations match this
candidate. No migration or version was allocated. The read-only main and frozen
history cannot establish a newer target revision for publication.

## Exact composed traces

The complete [composed output](evidence/retained-recovery-pg17-composed/composed.txt)
and machine-readable [identities](evidence/retained-recovery-pg17-composed/identities.json)
record the following. Each case has its own database and private bare repository.

| Identity / commit | Clean integration | Actual conflict |
| --- | --- | --- |
| Task | `7ffdfc53-397a-4e9d-aa4e-af057d0f12b1` | `0e108c84-e268-4c89-beb2-e9c695553ed0` |
| Original admitted source | `ee08e7ac169f6a7dff4139fc4e3e6a6a55d9b6b1` | `6265f6ef063a5ffa2960528abf197244774627fd` |
| Original retained implementation | `06f7b1a688974a2486d5085e33ac52f028c5c5b5` | `90a6fa9ba4a6c06452135423ddb60f58b8c46464` |
| Externally advanced main / recovery admission | `7ef1104cfca071d950571d167a40c3fc451b8be0` | `624ddd69701c366dbe73280611165bb41b218297` |
| Original attempt | `dbab159a-3e33-5ee3-8426-a9f3b8a40432` | `12496dda-1518-5cf5-8541-86182577ea89` |
| Original report | `e790f534-38f0-4478-a8d3-e75c304b1916` | `1c1c8547-5b6c-444b-a449-c3e8c69d5df2` |
| Supervisor recovery operation | `0dcaae00-5fcd-4035-84a6-5c97618da5fd` | `3e478ad3-da3c-4daf-9bc2-f99df41c0301` |
| Integration attempt | `f76fc12d-4eef-50c7-abe6-aebe0093ae32` | `918596cd-aef5-571d-8741-5dd48c4b2932` |
| Integration result | `b388f35e-5da5-4d79-a995-2be528bce441` | `f3f4727b-e93e-4ead-8322-17f44949f62c` |
| Integrated / published head | `8fa5bb8b5d40406043ba0427d235287b4e8142f9` | No publication; main stays at target above. |
| Exact-head CI operation | `bb5d9873-eed4-4f50-bbbb-211ebde1947e` | No passing CI or completion attested. |
| Confirmed settlement operation | `df1eeb54-9700-4ee7-a9a1-5f3cd63c1a78` | None. |

Both original admissions are checked against their exact externally advanced
source commits. Both recovery admissions are checked against the next exact
main commit. Supervisor `task.retry` with `fresh=true` is sent twice before
admission and once after the result, using the same operation and bytes. The
production retained-input owner reads the real binary diff, stores its plan and
binds exactly one new attempt. The synthetic worker retrieves the
full plan from its ordinary startup and applies those bytes with `git apply --3way`,
and uses a separate recovery branch; the original saved ref never moves.

In the clean case, the result initially holds for missing integration CI. The
worker's integrated head is verified to descend from the concurrent target and
to contain both the retained implementation and the unrelated file. The actual
`git diff --check` command on that exact head exits 0; the supervisor records it
through `result.integration.check` twice with one immutable operation. The normal
Git publication owner fast-forwards main to that head. The resulting server
settlement is `confirmed`, has `dispatch_count=1`, and has one corresponding
confirmed SQL row. The Graph completion peer counts one successful version CAS.
Replaying the recovery action and the CI receipt creates no second attempt or
completion. Original report bytes, original source manifest/receipt/acknowledgment,
original saved ref and the original live Git retention handle are preserved.

In the conflict case, real `git apply --3way` fails and `git diff --diff-filter=U`
identifies exactly `source`. The single integration attempt reports that conflict
through the normal result owner. Supervisor `result.show` surfaces the blocked
conclusion and path, with exactly one report. The replacement assessment returns
`retained_integration_attempt_exhausted`. Main stays at the concurrent target;
original report bytes, source receipt, saved ref and live handle stay intact.

The 5 SQL component tests independently cover wrong-head CI refusal, immutable
CI replay, red CI and exhaustion, the pending human gate, changed-task refusal,
and the missing-head preservation case. The named-main component and the
sibling-recovery regression use simulated Git replies. The 2 delivery tests
exercise bounded retained input/check receipts and real patch application with
unrelated edits and conflict. Their passes complement the composed traces; they
are not counted as real supervisor/Git publications.

## Acceptance and limits

1. Met: the exact source, retained and target commits, task, original/recovery
   attempts, results, recovery/CI operations and settlement are recorded above.
2. Met: the clean composed test runs the supported supervisor action, actual
   exact-head CI and the normal real-Git fast-forward owner, preserving the
   concurrent edit.
3. Met: identical recovery and CI requests leave one integration attempt, one
   confirmed settlement and one Graph completion.
4. Met: a real conflict is reported once to the supervisor, preserving the old
   result/source/ref/handle and leaving main untouched.
5. Met: real owner traces, direct contract assertions and per-component tests
   are distinguished, with their simulation boundaries stated explicitly.
6. Met: exact reproducible commands, nonzero counts, executable/source provenance,
   PostgreSQL version, migrations, early failures and their dispositions are
   retained. No new production wiring defect was established by the final serial
   scenarios; no server production change was needed for them on supplied main.
7. Met: the marketplace owner checkpoint remains open; production refs and all
   original retained results are untouched.

Limits: this qualifies local fast-forward delivery with a synthetic worker/host,
checkpoint-transfer receipts and Graph peer. It does not qualify a physical
worker/model, real Graph deployment, Docker workflow, the delivery-enrolled
pull-request playbook or hosted CI. The disposable repository's CI is its exact
patch check and content/ancestry assertions, not an external project's CI suite.
The isolated poll HTTP 409s observed alongside a competing build remain
unclassified and are reported for the aq-server owner; a causal load relationship
and a production defect were not established. Full workspace checks and deployed
service logs were not requested or run. AQ owns any newer-main integration,
publication and hosted checks. No unresolved merge paths were supplied or found.
Build products, downloads and caches remain outside the retained workspace;
all foreground checks have exited and test Git owners report drained.
