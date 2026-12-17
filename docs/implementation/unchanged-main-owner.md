# Unchanged-main freshness: external owner finding

The defect belongs to **aq-git**, owned by the Git supervisor / aq-platform/aq-git
maintainers. The server must continue rejecting an expired sync receipt. No server
production code, Git dependency pin, migration, shared service, credential, or
production ref was changed. Restored only the retained opt-in real-Git source
module and its declaration so the reproduction is reviewable on current main.

## Retained inputs

Server main supplied to this attempt: `3835827b60fbbcaf902937f120c90da9364ae3a5`.
The original result `e4be5f5a-a3f0-447b-a9b6-896e24117785` was read through
`result.review.show` and `result.review.patch`, revision
`fd5c93cd660fbde1aca3146e47d7d57b48dcfb773f77a3b403919f3d24b866a4`.
AQ served its retained patch with head `3aebc46de269f1cd9bc39ab4cdadaaad6274c325`,
base `0ccd1ac42211f1844394c5d9fc2cd49772793c72`, 70503 bytes, SHA-256
`31465f7705619ab6ee115ff134a27638e6b8505dc418fb2ebd23746654c0109a`.
The original report identifies temporary tested commit
`73be0e9e8059a8e5f5f62fc79d61f255836f39c8`; that object is absent from the
provided Git history. These two head identities are recorded separately.

The entire patch was applied unchanged in `/tmp/aq-review` for inspection,
including `retained-recovery-pg17-postmerge.md`. Both restored Rust files compare
byte-for-byte with that patch. Their Git blob IDs are
`204d511bbc32af69eae1f10b96d956d9f4831a52` (`profiled_source.rs`) and
`708e169bac9884bf5c4dd5dea4ee5fb7c0c5eb69` (`real_git.rs`). The existing native
unchanged-main offer test is already in supplied main and remains unchanged.
The original retained ref `aq.git-task-ref/e4be5f5a-a3f0-447b-a9b6-896e24117785`,
result and all production refs remain untouched.

## Root cause and ownership

Owner comment `717f5ec8-7847-465a-bf1d-976725d0a002` requires a Git binary
built from merge `6b91451f0ef2d04942bb677cb0f26db43dde3c83` or a descendant,
advertising `repo.retain_ref`, with a central binding allowing the requested ref.
The installed pinned 0.2.0 binary lacks this operation; version alone is insufficient.

In that merge, [the owning source](https://github.com/aq-platform/aq-git/blob/6b91451f0ef2d04942bb677cb0f26db43dde3c83/crates/aq-git-core/src/retain_ref.rs#L76) reads the new sync's
`completed_at_ms`, but line 99 returns `last.synced_at_ms` when the head and
active handle are unchanged. Two **different successful operation IDs** therefore
return the original timestamp after a new sync. The retained direct probe was
rerun unchanged against the identified binary; its [requests and replies](evidence/unchanged-main-owner/direct-git-probe.txt)
show both successful receipts with `synced_at_ms=1797492697105`. The second
operation is over a second later, with the same head and retention handle.
The [capabilities](evidence/unchanged-main-owner/capabilities.json) advertise
`repo.retain_ref`; the probe records `mode=central`, binding generation 1 and
`allowed_refs=["refs/heads/main"]`. No unsupported-feature or binding refusal
explains this failure.

Current main's `aq-delivery/src/main_sync/follower.rs` faithfully records that
receipt and rejects it outside `main_freshness_ms`, retrying once under a new
operation ID. Both receipts remain stale. `main_sync.rs::record` already updates
same-head timestamps with `GREATEST` and refuses a changed head under the same
handle. `source/selection.rs::apply_sync` already stamps the source assembly
when the verified sync is applied. These server paths compare unchanged with
`/aq/main`. Replacing Git's stale timestamp with server wall time would discard
freshness evidence. The owning Git path must return the completed observation's
time for a new operation while preserving handle reuse and operation replay.
This task expressly forbids changing another project, so no Git fix was made.

## Executable provenance and commands

All builds, downloads and caches are under `/tmp`. PostgreSQL was provided as a
disposable loopback service before this attempt; no additional service request
or shared service modification was necessary.

```sh
curl -fsSL https://github.com/aq-platform/aq-git/archive/6b91451f0ef2d04942bb677cb0f26db43dde3c83.tar.gz -o /tmp/aq-git-6b91451.tar.gz
tar -xzf /tmp/aq-git-6b91451.tar.gz -C /tmp
cd /tmp/aq-git-6b91451f0ef2d04942bb677cb0f26db43dde3c83
export PATH=/tmp/aq-cargo/bin:$PATH
export RUSTUP_HOME=/tmp/aq-rustup CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR=/tmp/aq-git-target
cargo build --locked -p aq-git-cli
```

Build exit 0. Source archive SHA-256:
`1f1f047823b30d39b7f84c5ba8f1be5b2ad92329118be1c165591c46e341635c`.
Built binary SHA-256:
`742aefa422781f6b25c567f28df25dbee206d036637fca91a2a3f963f9609e4b`,
matching the retained reproduction's binary exactly. Rust/Cargo 1.96.1.
Git `/opt/git/bin/git` (also `/usr/local/bin/git`) reports 2.56.0, SHA-256
`19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1`.
`psql "$DATABASE_URL" -Atc 'show server_version'` exited 0:
`17.12 (Debian 17.12-1.pgdg12+1)`.

`python3 /tmp/probe-retain-repeat.py` exited 0; its foreground owner exited 0.
The [retained probe script](evidence/unchanged-main-owner/direct-git-probe.py)
uses only disposable local repositories and prints observations, not a passing
admission assertion.

Server checks use these exports from `/aq/work`:

```sh
export PATH=/tmp/aq-cargo/bin:$PATH
export RUSTUP_HOME=/tmp/aq-rustup CARGO_HOME=/tmp/aq-cargo CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR=/tmp/aq-target PYTHONPYCACHEPREFIX=/tmp/aq-pycache
export AQ_TEST_GIT_CANDIDATE=/tmp/aq-git-target/debug/aq-git
export AQ_TEST_GIT_CANDIDATE_SHA256=742aefa422781f6b25c567f28df25dbee206d036637fca91a2a3f963f9609e4b
export AQ_TEST_GIT_EXECUTABLE=/opt/git/bin/git
export AQ_TEST_GIT_EXECUTABLE_SHA256=19eb3422593d82ccc1404badfd901ec3ababb70f07d4ca5ff4bbfdbb284cbeb1
```

## Current-tree results

The restored Rust blobs above were unchanged throughout these checks. Server
production files are unchanged from supplied main. Full test names and selected
counts are retained in [checks.txt](evidence/unchanged-main-owner/checks.txt).

| Exact command | Exit; passed / failed / ignored |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source::real_git:: -- --ignored --nocapture` | 101; **1 / 1 / 0** |
| `cargo test -p aq-server --test it_native --locked --features recovery-test-support native_initial_grant::published::actual_git::unchanged_main_refreshes_at_completion_and_publishes_an_offer -- --ignored --nocapture` | 101; **0 / 1 / 0** |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support profiled_source:: -- --nocapture` | 0; 3 / 0 / 2 (the two opt-in tests ran separately above) |
| `cargo test -p aq-server --test it_profiled --locked --features recovery-test-support auto_settlement56::local_integration:: -- --nocapture` | 0; 5 / 0 / 0 |
| `cargo test -p aq-delivery --lib --locked local_integration:: -- --nocapture` | 0; 2 / 0 / 0 |
| `cargo test -p aq-delivery --lib --locked main_sync:: -- --nocapture` | 0; 7 / 0 / 0 |

**20 distinct selected tests: 18 passed, 2 failed.** There are no unexecuted
selected opt-in tests. Component passes do not prove a successful real offer.

The [real-source trace](evidence/unchanged-main-owner/real-source.txt) passes
`named_main_admits_the_exact_external_commit_before_retained_recovery` and fails
`unchanged_main_refreshes_before_retained_recovery_admission` with
`SourceObservation(ObservationExpired)`. Both real foreground Git owners report
drained; the retained local commit and concurrent remote target preservation
assertions execute before the failure assertion.

The [native offer trace](evidence/unchanged-main-owner/real-offer.txt) fails
`unchanged_main_refreshes_at_completion_and_publishes_an_offer`: HTTP 409,
`source_code=source_observation_expired`, stage `initial source read`.
Initial and latest sync timestamps both remain `1797493765472`, with refusal
recorded at `1797493768403`. Head
`1c8a4e1f82e4b39b3e80dec2eaf16c6aa3a9075f`, handle
`72e2f241-fd54-407a-8119-dc550f11cd50`. Its disposable daemon exits successfully
before the failure assertion. No real publication offer or settlement is claimed.

The passing source checks cover moved main, exact handle/head acceptance,
forged sync evidence rejection, released retention, original observation age,
and a bounded retry followed by refusal when the second receipt is also stale.
The seven delivery freshness tests cover the finite freshness window, exact
scope/head/handle, malformed replies and retry identity. These protections remain
unchanged; a server-side timestamp rewrite would bypass the failing boundary.

| Other exact command | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --test it_native --locked --features recovery-test-support --no-run` | Exit 0; both binaries built. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Exit 0. |
| `cargo fmt --all --check` | Exit 0. |
| `python3 scripts/migration_catalog.py` | Exit 0; 302 contiguous migrations. |
| `python3 scripts/check-test-targets.py` | Exit 0; all entry points have Cargo targets. |
| `python3 scripts/renumber-migrations.py --root /tmp/aq-review --check` | Exit 0; 0 new migrations after supplied main 0302. |

`origin/main` in the disposable review checkout was set to the supplied immutable
main `3835827b60fbbcaf902937f120c90da9364ae3a5`; no remote fetch or merge was
possible from the offline source. No migration was changed. The initial test
build failed because the sandbox lacked a C linker; after installing the toolchain
outside the workspace, the no-run build and checks above completed.

Both feature checks exited 0:

```sh
cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server --test it_profiled --test it_native -- -D warnings
cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings
```

Final `git --git-dir=/tmp/aq-review/.git --work-tree=/aq/work diff --cached --check`
and a manual diff review passed. Build artifacts remain outside the workspace;
all original build/test sessions were awaited and their exit statuses collected.

The permitted external-project disposition applies: **aq-git owns the defect**.
The required real refresh and publication offer remain unproved until that owner
fixes and qualifies the completion timestamp contract. No server workaround is
included. Full workspace tests, worker/Docker smoke, external CI and CodeScene
were not run.
