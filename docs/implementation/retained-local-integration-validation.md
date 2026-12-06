# Retained local publication integration: validation

Task: `91effeff-8e21-57e6-8375-01210ef99bc2`.
This records source changes and sandbox checks, not deployment or independent
task acceptance. See the [operating procedure](../operations/retained-local-integration.md).

The change refreshes named local fast-forward source admissions even with a
warm cache; uses that admitted commit as the publication lease; and extends
the existing supervisor `task.retry` fresh-start journal with immutable retained
patch/provenance/criteria input and one integration attempt. Migration 0217 owns
that immutable input and attempt binding. `result.integration.check` records a
scoped supervisor/owner attestation of executed CI on the exact retained head.
The existing check, publication dispatch and Graph compare-and-set owners decide
publication/settlement. A CI receipt grants no independent human approval.

The 28 changed crate source/test/migration/text files have source fingerprint
`8dda615fa8c41a43c20603598ecedf0ea2dd0b2cd7835470e5e56330694a2a13`:
SHA-256 over sorted relative paths, each followed by NUL and its raw SHA-256
file digest. Documentation is excluded. The workspace has no Git HEAD to name.

## Executed checks

Cargo used `CARGO_TARGET_DIR=/tmp/aq-target`; final checks also used
`CARGO_HOME=/tmp/aq-cargo`. Python caches were redirected to `/tmp` and the
initial script cache was moved out of the worktree. No project commit or push
was made; Git commits and pushes in the test are confined to a disposable local
bare repository under `/tmp`.

| Command | Actual outcome |
| --- | --- |
| `cargo test -p aq-delivery --lib main_sync:: --locked` | 4 passed. |
| `cargo check -p aq-server --tests --locked` | Passed at the intermediate source checkpoint. |
| `cargo test -p aq-delivery --lib local_integration:: --locked` | 2 passed, including the real bare-repository scenario. |
| `cargo test -p aq-delivery --lib --locked` | 161 passed. |
| `cargo test -p aq-command-registry --lib --locked` | 33 passed. |
| `cargo test -p aq-supervisor-control --lib owner::tests:: --locked` | 13 passed, including own-project acceptance and other-project refusal for the CI receipt route. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server --test it_profiled -- -D warnings` | Passed on the final source, including the modified SQL/HTTP scenarios. |
| `cargo fmt --all --check` | Passed after formatting. |
| `python3 scripts/migration_catalog.py` | Passed; 217 contiguous migrations. |
| `python3 scripts/build-budget.py` | Passed local ceilings: 74 integration test binaries (limit 75), aq-server 116853 library lines (limit 150000). Main-history comparison unavailable. |
| `python3 scripts/renumber-migrations.py --check` | Unavailable: no Git metadata or `origin/main`. |

The bare-repository scenario advances named main externally, models admission
using the exact remote commit, retains an implementation on it, then advances main again.
It observes the old result's normal push refusal, applies the supplied exact
patch with three-way integration on the new main, runs an actual shell check
of the integrated and unrelated files, publishes by normal fast-forward and
asserts the original head and serialized input are unchanged. A competing edit
produces an actual unresolved Git conflict. The other new unit test verifies
complete bounded input, patch digest checking, a red CI exit and absence of any
human approval in the integration instruction.

## Checks requiring CI

`DATABASE_URL` is unset. PostgreSQL packages were downloaded/extracted under
`/tmp`; the sandbox rejected
`setpriv --reuid=nobody --regid=nogroup --keep-groups id` with
`setresuid failed: Operation not permitted`, so a PostgreSQL server could not
be started. No database-backed test is claimed to have passed.

The changed `profiled_source::named_main_follows_remote_pushes_through_synced_retained_heads`
case verifies admission against a refreshed retained main despite an earlier AQ
publication. The four new tests under
`profiled_results::auto_settlement56::local_integration::` cover the real SQL/HTTP
owners with synthetic worker/Git evidence: exact CI binding and replay, one
publication and Graph settlement, unchanged original report bytes, red CI and
bounded replacement, a pending human policy and a changed Graph task. The
retained-input row is explicitly injected at its owner seam in those fixtures;
they do not claim an end-to-end worker/provider run.

Run these with PostgreSQL:

```sh
cargo test -p aq-server --test it_profiled --locked profiled_source::
cargo test -p aq-server --test it_profiled --locked profiled_results::auto_settlement56::local_integration::
cargo nextest run -p aq-server --locked --no-fail-fast --profile ci --features recovery-test-support --test it_server -E 'test(/^execution::/) | test(/^readiness::/)'
```

The full workspace test suite and CodeScene were not run. `/aq/main` is absent
and this workspace has no `.git`, so fetching/merging main, migration comparison
and the build-budget ratchet against main cannot be checked here. The migration
must be reconciled with main by the normal delivery checks.

An initial copied Cargo cache could not unpack its existing `.cargo-ok` marker;
re-extracting the cache under `/tmp/aq-cargo` resolved it. Initial formatting
checks reported the new edits; the final formatting check above passed. Neither
was a failed runtime assertion. The two saved before/after source diffs and
the changed source files were reviewed before handoff.
