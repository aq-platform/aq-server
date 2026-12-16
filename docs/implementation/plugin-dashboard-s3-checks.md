# Plugin dashboard S3 verification

Implemented the Owner command route over startup discovery, derived keys,
shared output validation, response mapping and logged event dropping. Added
real package/child integration cases to the existing `it_dashboard` binary.
No response store, grant requirement, contract-model change or live install.

Changed files:

- `crates/aq-server/src/plugin_assets.rs`
- `crates/aq-server/src/plugin_assets/commands.rs`
- `crates/aq-server/tests/it_dashboard/dashboard_plugins.rs`
- `crates/aq-server/tests/it_dashboard/dashboard_plugins/commands.rs`
- `crates/aq-server/tests/fixtures/plugins/test/bin/test`
- `crates/aq-server/tests/fixtures/plugins/example/plugin.toml`
- `crates/aq-server/tests/fixtures/plugins/example/contracts/registry.json`
- `crates/aq-server/tests/fixtures/plugins/example/contracts/notes.json`
- `crates/aq-server/tests/fixtures/plugins/example/bin/example`
- `crates/aq-server/tests/fixtures/plugins/example/dashboard/index.js`
- `crates/aq-server/tests/fixtures/plugins/example/test_fixture.py`
- `crates/aq-server/tests/fixtures/plugins/example/test_module.mjs`
- `docs/specs/0018-plugins.md`
- `docs/implementation/plugin-dashboard-s3-checks.md`

## Executed checks

- `python3 crates/aq-server/tests/fixtures/plugins/example/test_fixture.py`
  — passed, one test: real executable invocation and byte-identical replay in
  temporary state, with the transport environment and AQ-23 response.
- `node crates/aq-server/tests/fixtures/plugins/example/test_module.mjs`
  — passed: real module registration, action submission, title, close/navigation
  and fresh page registration with URL subpath, using a host stub. **Not a
  browser or paired listener run.**
- `LD_LIBRARY_PATH=/tmp/aq-rustc/rustc/lib /tmp/aq-rustfmt/rustfmt-preview/bin/rustfmt --edition 2024 --check crates/aq-server/src/plugin_assets.rs crates/aq-server/tests/it_dashboard/dashboard_plugins.rs`
  — passed, including their new child modules. Official stable rustc/rustfmt
  components were downloaded under `/tmp` for formatting only.
- `python3 scripts/migration_catalog.py` — passed, printed `297`.
- `psql "$DATABASE_URL" -Atc 'select version()'` — passed, PostgreSQL 17.12.
- `GIT_INDEX_FILE=/tmp/aq-review-index git -c safe.directory=/aq/git-source --git-dir=/aq/git-source --work-tree=/aq/work diff --check`
  — passed using a temporary index initialized from `head`; diff reviewed,
  including reading new files. Budget configuration, test target declarations
  and `0023-scoped-playbooks*` separately compared byte-for-byte with `head`:
  unchanged.

## Pending protected/recovery checks

The initial PATH has no Cargo, rustc or cc. Formatting used isolated downloaded
components; Cargo and cc remain unavailable. These commands were attempted:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo nextest run -p aq-server --locked --test it_dashboard -E 'test(/^dashboard_plugins::/)'
cargo nextest run -p aq-server --locked --test it_playbook -E 'test(/^playbook_plugins::/)'
cargo nextest run -p aq-playbook-host --locked --test catalog -E 'test(/^plugins::/)'
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings
cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings
python3 scripts/build-budget.py
```

Every Cargo command exited 127 (`cargo: command not found`). The budget script
exited 1 because `cargo metadata` could not start (`FileNotFoundError: cargo`).
Compilation, integration assertions, playbook regression, clippy and budget
qualification remain pending on the submitted revision with Rust/build tools
and disposable PostgreSQL 17. No tests were simulated or reported as live.

`git fetch origin main` failed because `/aq/work` has no Git repository;
`python3 scripts/renumber-migrations.py --check` exited 2 for the same reason
when resolving `origin/main`. Main merging and that check remain pending in
protected delivery. No migrations were changed.

Paired dashboard browser testing is unrun: this checkout has no dashboard host
or browser suite. The server tests use a synthetic dashboard app bundle and do
not prove browser routing, React rendering, dialog focus or containment.
`docs/specs/0018-plugins.md` documents the same fixture scenario against a
compatible disposable AQ listener without interception, at root and `/aq/team`.
Fixture checks and paired browser/listener runs must be reported separately.
