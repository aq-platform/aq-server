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

## Current sandbox verification (2026-12-16)

The supplied source retains S3 at `aa48f22d331baa2160db631ba9aa3dc3570c9dff`
with main integrated by AQ. Reviewed the retained route, integration cases,
fixtures, shared transport/validator and operator documentation. This attempt
adds assertions to the real example integration case for protocol, full command,
project, input, half-contract deadline and the derived key on both child calls.
No production code, budget configuration, migrations or scoped-playbooks specs
were changed in this attempt. Git publication is handled by AQ after handoff.

The historical results below belong to the predecessor sandbox. They are not
current verification. In particular, its passing line count is now stale.

Current commands and observed results:

- `python3 crates/aq-server/tests/fixtures/plugins/example/test_fixture.py`
  — passed, one real executable/replay test.
- `node crates/aq-server/tests/fixtures/plugins/example/test_module.mjs`
  — passed, real module with a host stub; **not a browser run**.
- `psql "$DATABASE_URL" -Atc 'select version()'`
  — passed, PostgreSQL 17.12; no server integration assertions ran.
- `python3 scripts/migration_catalog.py` — passed, printed `297`.
- `GIT_INDEX_FILE=/tmp/aq-review-index git -c safe.directory=/aq/git-source --git-dir=/aq/git-source --work-tree=/aq/work diff --check`
  — passed; reviewed the retained S3 diff and this attempt's test/report diff.
- `python3 scripts/renumber-migrations.py --check` — exit 2, no Git repository
  or `origin/main` in the work directory. Main was integrated by AQ at startup.

Initially Cargo, rustc, rustfmt and cc were absent. Official Rust 1.96.1 Cargo,
rustc and rustfmt archives were extracted under `/tmp/aq-tools`. Subsequent
commands used:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export CARGO_HOME=/tmp/aq-cargo-home
export PATH=/tmp/aq-tools/cargo/cargo/bin:/tmp/aq-tools/rustfmt-preview/rustfmt-preview/bin:/tmp/aq-tools/rustc/rustc/bin:$PATH
export LD_LIBRARY_PATH=/tmp/aq-tools/rustc/rustc/lib
```

- `cargo fmt --all --check` — passed after the new assertions.
- `python3 scripts/build-budget.py` — **failed**, exit 1: 74 integration test
  binaries (ceiling 75); aq-server 150,054 library lines (allowance 150,000).
  The frozen-main comparison command recorded below was rerun with these paths:
  also failed, exit 1; `/aq/main` has 74 binaries and 149,972 aq-server lines.
  The excess is 54 lines. The task prohibits editing `build-budget.toml` or
  removing/moving code solely to lower the line count; neither was done.
- All three focused `cargo nextest` commands and all three `cargo clippy`
  commands in “Pending protected/recovery checks” were attempted: each exited
  101 because that Cargo subcommand is absent. On the initial PATH the focused
  nextest commands exited 127 because Cargo itself was absent. Compilation,
  integration, playbook regressions and clippy remain **pending** with complete
  build tools. `cc` remains absent.

The only executable fixture runs here are the Python and Node checks above.
The paired browser/listener scenario is unrun: the dashboard host and browser
suite are outside this checkout. The retained reproduction instructions apply.
The budget failure remains outstanding for protected delivery; a passing check
must not be inferred from predecessor results.

## Historical predecessor verification

## Retained-delivery repair

The previous protected check reported 150,009 aq-server library lines against
150,000 allowed. This attempt changes only `src/plugin_assets/commands.rs`
and this report. The route now uses a named handler with the startup plugin
handle supplied through Axum's `Extension`, combines plugin/contract lookup
under the same 404, and returns a typed status/JSON pair. This removes the
manual captured-handle clone and repeated response conversions, preserving
authorization order and response bodies. Library size is now 149,997 lines.
`build-budget.toml` is untouched. Supplied main integration changes outside S3
were left as received.

## Executed checks on this attempt

The initial PATH has no Cargo, rustc, rustfmt or cc. Official Rust 1.96.1
Cargo, rustc and rustfmt components were downloaded and extracted under `/tmp`
for metadata and formatting. No linker, nextest or clippy is installed.
Downloads, temporary indexes and caches are outside the work directory.
Commands below that use these isolated components used:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export PATH=/tmp/aq-cargo/cargo/bin:/tmp/aq-rustfmt/rustfmt-preview/bin:/tmp/aq-rustc/rustc/bin:$PATH
export LD_LIBRARY_PATH=/tmp/aq-rustc/rustc/lib
```

- `python3 crates/aq-server/tests/fixtures/plugins/example/test_fixture.py`
  — passed, one test: real executable invocation and byte-identical replay in
  temporary state, with the transport environment and AQ-23 response.
- `node crates/aq-server/tests/fixtures/plugins/example/test_module.mjs`
  — passed: real module registration, action submission, title, close/navigation
  and fresh page registration with URL subpath, using a host stub. **Not a
  browser or paired listener run.**
- `cargo fmt --all --check` — passed using the isolated components above.
- `python3 scripts/build-budget.py` — passed with isolated Cargo: 74 integration
  binaries (ceiling 75), aq-server 149,997 lines (allowance 150,000). No local
  `origin/main`, so the normal command checked ceilings only. Before isolated
  Cargo was available, it exited 1 with `FileNotFoundError: cargo`.
- The script's measurement/comparison functions also passed against the
  supplied frozen `/aq/main` tree (74 binaries, aq-server 149,915 lines). Exact
  command, with the environment above:

```sh
python3 - <<'PY'
import importlib.util
from pathlib import Path
import tomllib
s=importlib.util.spec_from_file_location('budget', 'scripts/build-budget.py')
b=importlib.util.module_from_spec(s);s.loader.exec_module(b)
base=Path('/aq/main')
base_tests,base_lines,_=b.measure(base)
base_budget=tomllib.loads((base/'build-budget.toml').read_text())
tests,lines,unbuilt=b.measure()
budget=tomllib.loads(Path('build-budget.toml').read_text())
state=(base_tests,base_lines,base_budget)
errors=b.check_tests(tests,unbuilt,budget['test_binaries']['max'],state)
errors+=b.check_libraries(lines,budget['lib_lines'],state,'/aq/main')
print('Frozen main:',base_tests,'test binaries;',base_lines['aq-server'],'aq-server lines')
assert not errors, errors
print('Frozen-main budget comparison: OK')
PY
```

- `python3 scripts/migration_catalog.py` — passed, printed `297`.
- `psql "$DATABASE_URL" -Atc 'select version()'` — passed, PostgreSQL 17.12.
- `GIT_INDEX_FILE=/tmp/aq-review-index git -c safe.directory=/aq/git-source --git-dir=/aq/git-source read-tree head`
  — passed; initialized a temporary review index.
- `GIT_INDEX_FILE=/tmp/aq-review-index git -c safe.directory=/aq/git-source --git-dir=/aq/git-source --work-tree=/aq/work diff --check`
  — passed. Read the command-route diff and retained S3 fixture/tests/docs.

## Pending protected/recovery checks

These exact commands were attempted both on the initial PATH (exit 127,
`cargo: command not found`) and with isolated Cargo above (exit 101, no such
command `nextest` or `clippy`):

```sh
cargo nextest run -p aq-server --locked --test it_dashboard -E 'test(/^dashboard_plugins::/)'
cargo nextest run -p aq-server --locked --test it_playbook -E 'test(/^playbook_plugins::/)'
cargo nextest run -p aq-playbook-host --locked --test catalog -E 'test(/^plugins::/)'
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings
cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings
```

Compilation, integration assertions, playbook regression and clippy remain
pending on the submitted revision with complete Rust/build tools and disposable
PostgreSQL 17. No tests were simulated or reported as live.

`python3 scripts/renumber-migrations.py --check` exited 2: `/aq/work` has no
Git repository or `origin/main`. AQ supplied the main merge at startup; live
fetch/merge and the migration ancestry check remain for protected delivery.
No migrations were changed.

Paired dashboard browser testing is unrun: this checkout has no dashboard host
or browser suite. Server tests use a synthetic dashboard app bundle and do not
prove browser routing, React rendering, dialog focus or containment.
`docs/specs/0018-plugins.md` documents the same fixture scenario against a
compatible disposable AQ listener without interception, at root and `/aq/team`.
Fixture checks and paired browser/listener runs must be reported separately.
