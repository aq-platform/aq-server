# Provider-record definition persistence regression

Assignment: c4d6cd89-5360-4cbb-ada8-3b5c086ee55d.

The runner identifies the starting source as
`6993999e079296007c524bbb3e8960586364d06c` (the merge of #736).
This sandbox has neither `.git` nor `/aq/main`, so that identity cannot be
independently verified here. No candidate commit or actual delivery merge
commit is available in this sandbox. No commit or push was performed.
The edited test file's SHA-256 is
`dfa1669b34945ca53fd2263f525ba82c08492ff5f06ce7d1a74d4518a2c613ae`.
This identifies local file content, not a Git candidate commit.

The change extends
`intelligence::provider_records::provider_add_applies_at_the_next_fence_without_a_restart`
in `it_access` to check the adapter, qualification and credential profile by
their emitted references after operation replay. Each must have one stored
row with matching body digest. The profile must contain the exact expected
canonical descriptor bytes and match the live credential reference. The
second server view must expose the same three persisted bodies after its
inventory admission fence. Production generation and offer code is unchanged.

## Commands and evidence

All Cargo checks use `export CARGO_TARGET_DIR=/tmp/aq-target`.

```sh
cargo test -p aq-server --locked --features project_environments,supervisor_full_access,provider_records --test it_access -- intelligence::provider_records::provider_add_applies_at_the_next_fence_without_a_restart --exact
cargo test -p aq-provider-records --locked --lib
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p aq-server --locked --features project_environments,supervisor_full_access,provider_records --test it_access -- -D warnings
cargo test -p aq-server --locked --features project_environments,supervisor_full_access,provider_records --test it_access -- intelligence::provider_records::generated_definitions_pass_result_startup_and_inventory_for_every_harness --exact
cargo fmt --all --check
python3 scripts/migration_catalog.py
python3 scripts/renumber-migrations.py --check
python3 scripts/build-budget.py
```

The published-image feature suite command copied from `.github/workflows/ci.yml`
was attempted with full selection:

```sh
CI_SCOPE=full CI_DOMAINS='' python3 scripts/ci-feature-run.py cargo nextest run --locked --no-fail-fast --profile ci -p aq-server --features project_environments,supervisor_full_access,provider_records --test it_server --test it_dashboard --test it_access --test it_native -E 'test(/^commands::/) | test(/^supervisor_turns::/) | test(/^intelligence::provider_records::/) | test(/^worker_api::control_.*(bundle_report|machine_scope)/) | test(/^native_placement::(bundle|desired_scope)/)'
```

It exited 101: `no such command: nextest`. No tests ran; pass/fail/skip counts
were not produced. PostgreSQL version is unavailable: `DATABASE_URL` is unset
and `command -v psql postgres initdb` finds no installed executables. No
shared or production PostgreSQL service was used.

`cargo fmt --all --check` passed after correcting formatting in the changed
test. `python3 scripts/migration_catalog.py` exited 0 and printed `279`.
`python3 scripts/renumber-migrations.py --check` exited 2 because no Git
repository or `origin/main` exists. `python3 scripts/build-budget.py` exited 0:
74 integration binaries, 146364 aq-server library lines, ceilings satisfied;
comparison against protected main was unavailable. `build-budget.toml` was
not edited.

The named PostgreSQL test compiled successfully, then exited 101 at
`test_support.rs:233`: `set DATABASE_URL via scripts/test-db: NotPresent`.
Counts: 0 passed, 1 failed, 0 ignored, 311 filtered out. Its new assertions
were not reached. The build completed in 10m 07s; it was allowed to finish
without a timeout.

`cargo clippy --workspace --all-targets --locked -- -D warnings` exited 0
without diagnostics. Its reported 16m 53s includes waiting for the named
test's Cargo build lock.

`cargo test -p aq-provider-records --locked --lib` exited 0: 10 passed,
0 failed, 0 ignored, 0 filtered out. This includes the Google profile
definition bytes/digest, stable generated versions, all catalog harnesses,
and one qualification per environment/runtime pair.

The targeted published-feature Clippy command listed above exited 0 without
diagnostics. The existing
`generated_definitions_pass_result_startup_and_inventory_for_every_harness`
test also exited 0 with the published-image feature combination: 1 passed,
0 failed, 0 ignored, 311 filtered out. These checks do not require PostgreSQL.

An attempt to prepare disposable PostgreSQL packages entirely under `/tmp`
also failed before downloading packages:

```sh
apt-get -o Dir::State::lists=/tmp/aq-apt/lists -o Dir::Cache=/tmp/aq-apt/cache -o Dir::Log=/tmp/aq-apt/log update
```

Exit 100: the package downloader could not call `setgroups`, `setegid` or
`seteuid` in this sandbox. No PostgreSQL service was started.

## Delivery verification still required

Before hand-in, the supervisor was sent the supplied base identity, exact
test path, proposed coverage and verification plan. AQ queued message
`15b3c24e-bf80-420b-b2f8-6c6c1c2b9192` to the global supervisor.

On the retained candidate and actual merged delivery tree, independently
verify Git commit identity and use an isolated disposable PostgreSQL database
or protected CI. Record `SELECT version()` and the migration catalog result,
then run the named test and the published-image suite above. Retain selected
tests and pass/fail/skip counts for each commit. This local source repair is
not evidence that those delivery checks passed.
