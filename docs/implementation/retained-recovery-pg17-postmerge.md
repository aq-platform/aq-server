# Post-merge retained-source qualification

Task `e2f7ae48-1829-546b-abfa-098512aa16b0`, continuation of retained result
`98cfb3b6-b158-470e-bf05-d95cf0685c31`, 2026-12-17. This records a new attempt's
observations. The predecessor's report and evidence remain unchanged.

The specified post-merge Git binary clears the earlier `unsupported_feature`
failure. The retained fresh-source reproduction passes. Two real-owner tests
then expose an unchanged-main freshness defect: a new `repo.retain_ref` operation
returns the old sync time, and the normal offer owner refuses admission with
`source_observation_expired`. Supervisor recovery, real publication, replay and
settlement are still unproved. No production fix is included.

## Exact inputs and executable provenance

The retry patch decoded to 22947 bytes and verified SHA-256
`d6e7208e3bfbe13fbc4d7ee5872edc851054bfbe0f8ce39c896de9d497da917b`.
`git -C /tmp/verifier apply --reverse --check /tmp/retained.patch` passed: all
seven file entries supplied in that patch were already present. Nothing was
reapplied or removed. The owner's description calls it a nine-file reproduction;
this attempt preserved every supplied patch entry and every retained file.

The supplied head is `35a48b3d4fae73a3e56d66cbc95fdd0f1f4398f5`, tree
`8b01971f026211c2323a7f256b98d606d04dbcc7`. Its parent merge
`86da9d3630a24c331238ed3d220fc54cbaee75ba` already contains original PR #431 head
`4b8e3eaecc73ea3a2d58c1a75c4452d55c8c8504` and supplied main
`0ccd1ac42211f1844394c5d9fc2cd49772793c72`. In the disposable verifier,
`git merge --no-edit 4b8e3eaecc73ea3a2d58c1a75c4452d55c8c8504` and
`git merge --no-edit origin/main` both returned `Already up to date.`
`origin/main` was set locally to the supplied immutable main, without fetching.

The final qualification code is represented by temporary verifier commit
`73be0e9e8059a8e5f5f62fc79d61f255836f39c8`, tree
`7168d6275d392916895b5c9c991df24d3cdda0f6`, parent the supplied head. This
commit adds only the qualification module changes; it excludes this new evidence
and document. It is an object in the disposable verifier, not a published ref.
Its [commit object](evidence/retained-recovery-pg17-postmerge/qualification-commit.txt)
is retained; `git hash-object -t commit` on that file reproduces its SHA.
The only Rust change from the retained head is in
`crates/aq-server/tests/it_profiled/profiled_source/real_git.rs`: capability and
binding evidence, a socket readiness probe, and the unchanged-main reproduction.
Production code, dependency pins and migrations are unchanged.

The Git source was downloaded from the immutable merge archive:

```sh
curl -fsSL https://github.com/aq-platform/aq-git/archive/6b91451f0ef2d04942bb677cb0f26db43dde3c83.tar.gz -o /tmp/aq-git-6b91451.tar.gz
tar -xzf /tmp/aq-git-6b91451.tar.gz -C /tmp
cd /tmp/aq-git-6b91451f0ef2d04942bb677cb0f26db43dde3c83
export CARGO_TARGET_DIR=/tmp/aq-git-target
export CARGO_HOME=/tmp/aq-cargo RUSTUP_HOME=/tmp/aq-rustup
export PATH=/tmp/aq-cargo/bin:$PATH
cargo build --locked -p aq-git-cli
```

Build exit: 0. Archive SHA-256:
`1f1f047823b30d39b7f84c5ba8f1be5b2ad92329118be1c165591c46e341635c`.
Binary `/tmp/aq-git-target/debug/aq-git` SHA-256:
`742aefa422781f6b25c567f28df25dbee206d036637fca91a2a3f963f9609e4b`.
Rust is 1.96.1 (`31fca3adb`); Cargo 1.96.1. Git is 2.56.0, executable
SHA-256 `19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1`.
PostgreSQL reports `17.12 (Debian 17.12-1.pgdg12+1)` via
`psql "$DATABASE_URL" -Atc 'show server_version'` (exit 0).

`/tmp/aq-git-target/debug/aq-git --state-dir /tmp/capability-probe --git-executable /usr/local/bin/git --json capabilities`
with the binary above exited 0; `result.operations` contains `repo.retain_ref`.
Each real-source test independently checks the live socket's capabilities and
prints the returned binding: `mode=central`, generation 1,
`allowed_refs=["refs/heads/main"]`, `allowed_targets=["refs/heads/main"]`.
The complete [provenance](evidence/retained-recovery-pg17-postmerge/provenance.json)
and [capabilities](evidence/retained-recovery-pg17-postmerge/capabilities.json) are retained.
The repository's original pinned binary was neither replaced nor repinned.

## Reproduction and observed defect

After building the exact Git source, run from `/aq/work` with PostgreSQL:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export CARGO_HOME=/tmp/aq-cargo RUSTUP_HOME=/tmp/aq-rustup
export PATH=/tmp/aq-cargo/bin:$PATH CARGO_BUILD_JOBS=2
export PYTHONPYCACHEPREFIX=/tmp/aq-pycache
export AQ_TEST_GIT_CANDIDATE=/tmp/aq-git-target/debug/aq-git
export AQ_TEST_GIT_CANDIDATE_SHA256=742aefa422781f6b25c567f28df25dbee206d036637fca91a2a3f963f9609e4b
export AQ_TEST_GIT_EXECUTABLE=/usr/local/bin/git
export AQ_TEST_GIT_EXECUTABLE_SHA256=19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1
cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::real_git:: -- --ignored --nocapture
cargo test -p aq-server --test it_native --locked --features recovery-test-support native_initial_grant::published::actual_git::unchanged_main_refreshes_at_completion_and_publishes_an_offer -- --ignored --nocapture
```

The first command exited 101: **1 passed, 1 failed**. The retained fresh-source
case passes. The added case observes the externally advanced main, observes the
next unrelated advance, waits 1100 ms with a configured 1000 ms freshness window,
and asks the actual source owner to observe unchanged main again. It returns
`SourceObservation(ObservationExpired)`. Before asserting the failure, the test
drains its Git owner and verifies the worker's retained commit and remote target
are intact. Both foreground-owner drain receipts are in the
[real-source trace](evidence/retained-recovery-pg17-postmerge/real-entry.txt).

The second command exited 101: **0 passed, 1 failed**. The existing normal-offer
qualification returns HTTP 409 and the durable refusal:
`source_observation`, `reason=observation_expired`,
`source_code=source_observation_expired`, `stage=initial source read`.
Initial and latest sync times are both `1797491041260`; the refusal was recorded
at `1797491044394`. The head is `ff8c12e3beccd68d12bffa28f9a83f3f707e240b`,
handle `4068454c-15d8-4778-9be4-152232c85d52`. The complete
[normal-offer trace](evidence/retained-recovery-pg17-postmerge/real-offer.txt) is retained.
This test's runtime and native test sources are unchanged from the supplied head.

The direct service [probe](evidence/retained-recovery-pg17-postmerge/direct-git-probe.py)
ran with `python3 /tmp/probe-retain-repeat.py` (exit 0); it prints requests and
responses, rather than interpreting them as an acceptance test. Two distinct
operation UUIDs 1.05 seconds apart return the same head, handle and
`synced_at_ms=1797490786506`. Its
[responses](evidence/retained-recovery-pg17-postmerge/direct-git-probe.txt) corroborate
why the server rejects a completed refresh. In Git merge `6b91451`,
`crates/aq-git-core/src/retain_ref.rs:99` returns `last.synced_at_ms` when reusing
a handle, after doing a new sync. AQ's `MainFollower::refresh` requires a fresh
observation and retries with a new operation; both completed replies remain old.
Disposition: preserve these reproductions for the Git/integration owner to resolve
the freshness contract. Do not weaken freshness, release a valid handle, fake a
reply or change production behavior in this verification task.

The first two-case execution had 1 pass and a fixture `ConnectionRefused` before
capabilities. The shared owner's socket path existed before it accepted clients.
The qualification module now waits for an actual connection; the rerun above
reached the intended source owner. The
[initial trace](evidence/retained-recovery-pg17-postmerge/initial-harness-race.txt)
is kept and is not counted as a production freshness failure.

## Identities and scope of evidence

Both real-source cases use disposable task `00000000-0000-0000-0000-000000000003`
in separate databases. These fixture attempts are not supervisor recovery attempts.

| Observation | Fresh case | Unchanged-main case |
| --- | --- | --- |
| Fixture attempt | `ba318422-fc94-4ced-9111-73543249e824` | `86208eb6-2357-400f-880c-9d593d2c8f35` |
| Source | `f904e0b69ad9d61241020ff4f0e2d64324cf2bc1` | `f904e0b69ad9d61241020ff4f0e2d64324cf2bc1` |
| Locally retained implementation | `c6538196d901952ede2bdce5a15d864f10140a4e` | `c6538196d901952ede2bdce5a15d864f10140a4e` |
| Concurrent remote target | `f2840baef8533f98012309ab29d5efd31c6e1ee8` | `dd7230b45ded8c862a6707a33e564589ada1ade3` |

No actual AQ retained result, recovery attempt or settlement was created by these
real-Git cases. Counts: 3 successful source-owner observations, 1 expired
source-owner observation, 1 refused normal offer; 0 supervisor recovery actions,
0 integration attempts, 0 real AQ publications, 0 settlements. The bare-repository
commits are fixture setup, not AQ delivery.

## Component checks and acceptance mapping

All commands below ran with the environment exports above; captured test output
is in [the evidence directory](evidence/retained-recovery-pg17-postmerge).

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support auto_settlement56::local_integration:: -- --nocapture` | Exit 0, 5 passed, 0 failed; rerun on the final qualification module. |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::named_main_follows_remote_pushes_through_synced_retained_heads -- --nocapture` | Exit 0, 1 passed, 0 failed. |
| `cargo test -p aq-delivery --lib --locked local_integration:: -- --nocapture` | Exit 0, 2 passed, 0 failed. |
| `python3 scripts/migration_catalog.py` | Exit 0, 302 contiguous migrations. |
| `python3 scripts/renumber-migrations.py --root /tmp/verifier --check` | Exit 0, no renumbering needed; 0 new migrations after supplied main's 0302. |
| `python3 scripts/check-test-targets.py` | Exit 0, all entry points have Cargo targets. |
| `cargo fmt --all --check` | Exit 0. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 0, warnings denied. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server --test it_profiled -- -D warnings` | Exit 0, warnings denied. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Exit 0, warnings denied. |

Migration `0217_retained_local_integrations.sql` is byte-identical to supplied
main (`cmp` exit 0), SHA-256
`9c4179ace07e649c2c00678eecec7044d083bc409a88f7020a8e8a84489fd3f3`.
No migration, source-line budget or production dependency pin was edited.

The five SQL tests cover exact-head CI and idempotent settlement with injected
retained input and simulated Git, a red CI receipt and exhausted retry, a pending
human review, changed-task refusal, and preservation when a report head is missing.
The named-main component uses a simulated Git peer. The two delivery tests cover
bounded patch input and actual Git patch integration, unrelated edits and conflict.
Their eight passes are component evidence. They do not prove supervisor retained
input creation or publication through the real Git owner.

There are **11 distinct selected tests: 9 passed and 2 failed** (8 component
passes, 1 real-source pass, 1 real-source expiry failure, 1 real-offer expiry
failure). Repeated runs and the initial socket race do not inflate these counts.

The active task's seven requirements remain assessed separately:

1. Not met in full: source, locally retained and target commits and fixture IDs
   are recorded; no real supervisor recovery or settlement IDs exist.
2. Not met: fresh source observation passes, but unchanged-main offer admission
   fails. Supported supervisor recovery plus exact-head CI and real fast-forward
   publication with the concurrent edit intact have not been established.
3. Not met: no supervisor recovery was admitted or replayed; one real integration
   attempt and settlement cannot be inferred from the SQL component test.
4. Not met: the real Git patch-conflict component passed, but no supervisor
   conflict trace was run. The new source tests verify main and the local retained
   head stay intact; they do not stand in for retained-result preservation.
5. Met: real-owner failures, source observations and component passes are
   distinguished, with their counts and limits above.
6. Met: exact commands, executable/source pins, PostgreSQL version, migration
   check, output, nonzero counts and defect disposition are retained.
7. Met: the marketplace owner checkpoint remains open. No checkpoint action,
   production task retry, push to main, force-push or change to PR #431/the original
   task 91effeff retained result was performed. All test pushes used disposable
   local repositories. No shared host service or credential was changed.

The full workspace test suite, worker/Docker smoke, external CI and CodeScene
were not run. The remaining supervisor/publication/replay/conflict qualification
must run after the real-owner freshness contract is resolved; this report does
not accept or publish the retained work.

Final diff review and `git --git-dir=/tmp/verifier/.git --work-tree=/aq/work diff --cached --check`
with the disposable final index passed. Build output, toolchain, downloads and
caches remain outside `/aq/work`; no background check is left running.
