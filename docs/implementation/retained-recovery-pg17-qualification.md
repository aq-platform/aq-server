# Retained publication qualification on PostgreSQL 17

Task `e2f7ae48-1829-546b-abfa-098512aa16b0`, independent attempt on
2026-12-17. This is qualification evidence, not acceptance or publication of
PR #431 or a marketplace owner checkpoint decision.

The supplied worktree initially matched main
`0ccd1ac42211f1844394c5d9fc2cd49772793c72`, tree
`fba921b8c51e057717a107a3caeb34b241c50681`. The read-only Git source's
`head` identifies `5fcc3a0dba07a36e598a20ef607531dc30d98561` and `base`
identifies the supplied main `0ccd1ac42211f1844394c5d9fc2cd49772793c72`;
the workspace contains AQ's supplied main integration. The retry
patch decodes to zero bytes and SHA-256
`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.
There was nothing to apply. In a disposable clone, merging original PR head
`4b8e3eaecc73ea3a2d58c1a75c4452d55c8c8504` into the supplied main reports
`Already up to date.` Its code is already present. No upstream ref was fetched,
pushed, force-pushed or changed.

The main tree plus the two Rust test changes has Git tree
`a3f9066ff4797390eb5ce18db5360aa608925af7` (documentation excluded).
This was constructed with the disposable clone’s index, without adding Git
metadata to the task workspace.

Prior evidence read: `retained-local-integration-validation.md`, the operating
procedure `docs/operations/retained-local-integration.md`, and the task's
verifier report for integration `c47c4ca5811e37e345daecf0204c29e325fe552a`.
Those passing component checks do not establish the missing supervisor/real-Git
composition. This attempt keeps that distinction.

## Real-owner entry failure

The added opt-in test
`profiled_source::real_git::named_main_admits_the_exact_external_commit_before_retained_recovery`
uses the existing foreground Git-owner qualification helper, a disposable bare
remote, two local clones, PostgreSQL, and the actual `source::observe` admission
owner. It records actual source, locally retained work and target commits, plus
the fixture's task and attempt IDs. It checks that the retained work and remote
main stay intact and drains the Git process before asserting admission. The
fixture attempt ID is not an admitted recovery attempt.

The repository-pinned and installed `aq-git 0.2.0` binary has SHA-256
`3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2`.
Its source revision in `vendor/git-candidate.json` is
`e75f7b4bc36a83ae5001fefa0d5f87618e87ad4a`. A direct real-socket probe
succeeds at `repo.register` and `repo.sync`, but `repo.retain_ref` returns:

```json
{"ok":false,"error":{"code":"unsupported_feature","message":"operation is not implemented or enabled","details":null,"retry":"manual"}}
```

The pinned source archive also has no implementation of `repo.retain_ref`.
AQ's production path is `source::observe` -> named main follower ->
`MainFollower::refresh` -> `repo.retain_ref`. Substituting a synthetic reply
here would bypass the boundary this task is meant to qualify.

Disposition: preserve the failing opt-in reproduction for the Git dependency /
server integration owner. No production fix, capability emulation or retained
result change is included. Supervisor retained-input creation, recovery attempt
admission, exact-head CI leading to real publication, recovery replay and
supervisor conflict surfacing remain unproved across this boundary. There are
no observed recovery attempt or settlement IDs from this reproduction. The
marketplace owner checkpoint remains open and untouched.

## Reproduction

Use PostgreSQL 17 and the explicitly reviewed executable pins. Build outputs,
Rust installation, registry downloads and Python caches stay under `/tmp`.
The sandbox initially lacked Rust and a C compiler; they were installed before
compilation. No Docker daemon or actual worker launch is claimed.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export CARGO_HOME=/tmp/aq-cargo RUSTUP_HOME=/tmp/aq-rustup
export PATH=/tmp/aq-cargo/bin:$PATH
export PYTHONPYCACHEPREFIX=/tmp/aq-pycache
export AQ_TEST_GIT_CANDIDATE=/opt/aq/bin/aq-git
export AQ_TEST_GIT_CANDIDATE_SHA256=3feca63cffa5065566f2c604fd00d4ad92e1bc367c62ec69bedd42c2b37f35d2
export AQ_TEST_GIT_EXECUTABLE=/usr/local/bin/git
export AQ_TEST_GIT_EXECUTABLE_SHA256=19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1
cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::real_git:: -- --ignored --nocapture
```

The Git executable reports 2.56.0; the database reports PostgreSQL 17.12.
The new qualification is ignored by default, as other external-Git qualification
tests are, and must be explicitly selected with `--ignored`.

## Executed component checks

These checks ran against the supplied main plus the new test module, with the
exports above. Their output is retained in
[evidence/retained-recovery-pg17](evidence/retained-recovery-pg17).

| Exact command | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support auto_settlement56::local_integration:: -- --nocapture` | Exit 0; 5 passed, 0 failed. |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::named_main_follows_remote_pushes_through_synced_retained_heads -- --nocapture` | Exit 0; 1 passed, 0 failed. |
| `cargo test -p aq-delivery --lib --locked local_integration:: -- --nocapture` | Exit 0; 2 passed, 0 failed. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_profiled --test it_server -- -D warnings` | Exit 0; warnings denied, including the added qualification. `CARGO_BUILD_JOBS=2`. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 0; workspace and all targets checked with warnings denied. `CARGO_BUILD_JOBS=2`. |
| `cargo fmt --all --check` | Exit 0 after installing rustfmt and formatting the added test. |
| `python3 scripts/check-test-targets.py` | Exit 0; all integration entry points have Cargo targets. |
| `python3 scripts/migration_catalog.py` | Exit 0; 302 contiguous migrations. |
| `python3 scripts/renumber-migrations.py --check` in `/tmp/aq-verifier` | Exit 0; no renumbering needed, 0 new migrations against supplied main at 0302. The work directory itself has no `.git`, so its direct invocation could not resolve a merge base. |

The verifier clone's `origin/main` was set locally to the supplied immutable
main SHA; no network fetch was used. Migration
`0217_retained_local_integrations.sql` is identical in `/aq/work` and `/aq/main`,
SHA-256 `9c4179ace07e649c2c00678eecec7044d083bc409a88f7020a8e8a84489fd3f3`.

The SQL tests cover exact-head CI, once-only publication and settlement with
injected retained input and synthetic Git replies; failed CI and exhausted
recovery; a pending human phase; a changed task; and a missing original report
head. The source-refresh test uses a synthetic Git peer. The two delivery tests
cover bounded/digest-verified recovery input and an actual bare-repository patch
integration, unrelated edit and Git conflict. None is relabeled as a passing
supervisor-to-real-Git publication or conflict trace.

## Observed real-owner run

The explicit real-owner reproduction exited 101: 1 test ran, 0 passed and
1 failed in 2.92 seconds after compilation. The immutable trace is
[real-entry.txt](evidence/retained-recovery-pg17/real-entry.txt). The production
admission call returned `SourceObservation(GitOperationFailed)`. Its independent
main-follower diagnostic returned
`GitReadRefused { code: Some("unsupported_feature"), operation_state: None }`.
The log confirms `SOURCE_RETENTION_OWNER_DRAINED` before the assertion fails.

| Observed identity | Value |
| --- | --- |
| Source commit after first external main advance | `e0b5b19e02004f2d18129a6b0def07b7b963928d` |
| Locally retained implementation commit | `e4e9aefcb07345dae8fefd7f8858f219dd3b218b` |
| Remote target after separate unrelated edit | `ba8ef5b20eaefa519e1d28ad3a8613f3d72494c5` |
| Disposable fixture task | `00000000-0000-0000-0000-000000000003` |
| Fixture attempt (not an admitted recovery) | `fe2b6ae0-ee53-4939-a884-80d465e79d35` |
| AQ retained-result / recovery-attempt / settlement IDs | None: admission failed before those owners could run. |

Coverage counts: 8 passing component tests; 1 failing real-owner admission test.
The real-owner test exercises 1 source admission and 1 additional main-follower
diagnostic, both against the real Git service. Successful real recovery
admissions, supervisor recovery requests, real AQ publications and settlements
are all 0; neither the eight component passes nor the locally retained Git
commit are counted as end-to-end recovery evidence. The separate target advance
in this entry test is fixture setup, not a claim of delivery having begun.

The first iteration of this new fixture used a current real-Git clock with an
expired synthetic binding proof. That setup returned `BindingExpired`; only
the fixture proof timestamp was corrected and the test rerun. The final trace
above reaches the intended production boundary. An earlier diagnostic command
`cargo test -p aq-server --test it_native --locked --features recovery-test-support native_initial_grant::published::actual_git::unchanged_main_refreshes_at_completion_and_publishes_an_offer -- --ignored --nocapture`
exited 101 because `AQ_TEST_GIT_EXECUTABLE` was not set. It reached no Git
operation and is not counted as a product failure. The new bounded reproduction
supersedes it with explicit pins; the older unbounded poll helper was not rerun.

The full workspace test suite, standalone-worker/Docker smoke, external CI,
CodeScene, supervisor recovery replay, real AQ fast-forward publication and
supervisor conflict surfacing were not run. The original retained result and
production project refs were untouched, and no marketplace checkpoint action
was taken. Completing this qualification needs a compatible real Git owner
with named-ref retention before exercising the remaining supervisor paths.

## Acceptance disposition

The active task's seven requirements are assessed in order:

1. Partial: actual fixture source, retained and target commits and task/attempt
   IDs are above. No AQ recovery result or settlement exists from this run.
2. Unproved: supported supervisor recovery, exact-head CI and actual AQ
   fast-forward delivery cannot be composed past the failed admission boundary.
3. Unproved: once-only integration/settlement after repeated real recovery is
   not inferred from the passing injected-input SQL test.
4. Unproved: the passing Git patch conflict is not a supervisor conflict trace.
5. Met: real-owner and component evidence are explicitly separated above.
6. Met: reproducible commands, output, nonzero test counts and the Git
   dependency defect's disposition are retained.
7. Met: the marketplace owner checkpoint was left open; no decision or other
   production-state action was attempted.

Both Clippy runs finished successfully. The final staged diff was reviewed and
`git --git-dir=/tmp/aq-verifier/.git --work-tree=/aq/work diff --cached --check`
passed. No `target` directory or build output was created in `/aq/work`.
