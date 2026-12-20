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
publication. No local merge or push was performed.

AQ recorded the qualification candidate as
`bda188a1b6145c48d5ac02ea4dc46643b7b2312f` through the authorized workspace
commit endpoint. The final formatting-only fixture refinement and resource retry record are
committed as `cf91cf035f2d29e8379fdebd25357174e7b2c97e`; that is the Rust
candidate for the checks below. Subsequent report/evidence additions do not change
the tested Rust source. There are no production Rust or migration changes in this qualification.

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
returns its byte-equivalent original result and a separate current status with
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
bare repository. Graph is the existing synthetic task/CAS peer.

Current main automatically reapplies a retained result after an unrelated target
move. The clean case therefore installs a temporary rejecting pre-receive hook
in its disposable remote to produce a real definitive publication refusal before
requesting supervisor recovery; the hook is removed before recovery. The conflict
case changes the same line on remote main. This differs from the older component
fixture's directly inserted unpublished settlement.

## Results and acceptance mapping

The lower-memory server build completed. These completed runtime checks are
on the current production tree plus this qualification module:

| Command (using the environment above) | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support auto_settlement56::local_integration:: -- --nocapture` | Exit 0; 5 passed, 0 failed, 0 ignored, 548 filtered out. |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::real_git:: -- --ignored --nocapture` | Exit 0; 2 passed, 0 failed, 0 ignored, 551 filtered out. |

The [SQL test output](evidence/retained-recovery-pg17-composed/component-sql.txt)
and [real-source output](evidence/retained-recovery-pg17-composed/real-entry.txt)
retain every selected test name and its outcome. Both real-source tests advertise
`repo.retain_ref`, use central bindings with allowed main, and drain their owners.
The unchanged-main case now reports `unchanged_main_admission_error=None`.
This is source-entry evidence; it does not itself prove supervisor recovery.

The normal-offer and composed recovery results, complete identity table and final
acceptance mapping are added after the remaining foreground checks finish.
