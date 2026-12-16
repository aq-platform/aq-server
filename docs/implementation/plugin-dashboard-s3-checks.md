# Plugin dashboard S3 verification

The supplied tree retains the S3 route, executable acceptance fixture, integration
tests and “Dashboard part” documentation. Its Git source is retained at
`/aq/git-source`, `head` = `f5787a503b986cccd811910a9af7f1fc730f7e71`, including
main `00539fb4c603c5413f5a3b752971fe481620dafa`. No source recovery or new
checkout was needed. AQ handles protected publication after handoff.

This attempt changes:

- `crates/aq-server/tests/it_dashboard/dashboard_plugins/commands.rs`: assert
  dropped-event warnings, plugin, command and count for valid and
  contract-invalid responses on both bases; malformed transport responses
  produce no dropped-event warning.
- `docs/implementation/plugin-dashboard-s3-checks.md`: replace stale historical
  verification with results for this attempt.

Reviewed the retained command route, authorization helper, startup overlay,
shared output validator, playbook caller, integration tests and fixture/docs.
The route requires Owner before project access and the startup allowlist,
derives the dashboard key and uses the existing child transport. No response
store or playbook grant was added. The tests exercise root and `/aq/team`, real
packages/children, the exact response table, replay/separation and event dropping.
The new logging assertions also cover invalid output with discarded events.

## Executed checks (2026-12-16)

- `python3 crates/aq-server/tests/fixtures/plugins/example/test_fixture.py`
  — exit 0, one real executable/replay test passed using temporary state.
- `node crates/aq-server/tests/fixtures/plugins/example/test_module.mjs`
  — exit 0, real module registration, submission, title, navigation and fresh
  page-subpath checks passed with a host stub. **Not a browser run.**
- `psql "$DATABASE_URL" -Atc 'select version()'`
  — exit 0, PostgreSQL 17.12. This only verifies database availability.
- `python3 scripts/migration_catalog.py` — exit 0, printed `297`.
- `python3 scripts/renumber-migrations.py --check` — exit 2: the work directory
  has no Git repository or `origin/main`. No migrations changed. AQ supplied
  main integration; fetch/merge and ancestry verification remain with delivery.

Cargo, rustc, rustfmt and cc were absent from the initial PATH. Official Cargo,
rustc and rustfmt 1.96.1 archives were downloaded and extracted under `/tmp`.
No build artifacts, caches or downloads were placed in the work directory.
Subsequent Rust/metadata commands used:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export CARGO_HOME=/tmp/aq-cargo-home
export PATH=/tmp/aq-tools/cargo-1.96.1-x86_64-unknown-linux-gnu/cargo/bin:/tmp/aq-tools/rustfmt-1.96.1-x86_64-unknown-linux-gnu/rustfmt-preview/bin:/tmp/aq-tools/rustc-1.96.1-x86_64-unknown-linux-gnu/rustc/bin:$PATH
export LD_LIBRARY_PATH=/tmp/aq-tools/rustc-1.96.1-x86_64-unknown-linux-gnu/rustc/lib
```

- `cargo fmt --all --check` — exit 0.
- `python3 scripts/build-budget.py` — exit 1: 74 integration binaries (ceiling
  75), aq-server **150,054 library lines, 54 over the 150,000 allowance**.
  No `origin/main` is available to the normal command, so it checks ceilings.
  The frozen-main comparison below also exited 1: main has 74 binaries and
  149,972 server library lines. Binary count is unchanged; line budget fails.
- `GIT_INDEX_FILE=/tmp/aq-review-index git -c safe.directory=/aq/git-source --git-dir=/aq/git-source read-tree head`
  — exit 0, temporary review index initialized.
- `GIT_INDEX_FILE=/tmp/aq-review-index git -c safe.directory=/aq/git-source --git-dir=/aq/git-source --work-tree=/aq/work diff --check`
  — exit 0. Reviewed this attempt's diff and retained S3 changes against base.

The budget failure remains unresolved. The task explicitly prohibits editing
`build-budget.toml` or removing/moving code solely to lower the line count;
neither was done. Production code, integration targets, and unrelated
`0023-scoped-playbooks*` specifications remain unchanged by this attempt.
A passing protected budget check must not be inferred from earlier reports.

Exact frozen-main comparison, with the environment above:

```sh
python3 - <<'PY'
import importlib.util
from pathlib import Path
import tomllib
s=importlib.util.spec_from_file_location('budget','scripts/build-budget.py')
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
for error in errors: print(error)
raise SystemExit(bool(errors))
PY
```

## Pending protected/recovery checks

Each command below was attempted on the initial PATH (exit 127, Cargo absent)
and after extracting Cargo (exit 101, `nextest` or `clippy` subcommand absent).
`cc` is also absent. Rust compilation, integration assertions (including the
new log assertions), and playbook regressions remain pending with a complete
build environment and disposable PostgreSQL 17. No Rust test passed here.

```sh
cargo nextest run -p aq-server --locked --test it_dashboard -E 'test(/^dashboard_plugins::/)'
cargo nextest run -p aq-server --locked --test it_playbook -E 'test(/^playbook_plugins::/)'
cargo nextest run -p aq-playbook-host --locked --test catalog -E 'test(/^plugins::/)'
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings
cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings
```

Fixture runs and paired browser/listener runs are separate. Only the direct
Python child and Node host-stub checks ran. This checkout has no paired
dashboard host/browser suite. No browser, React, dialog focus, routing or
containment qualification is claimed. Server integration tests use a synthetic
app bundle and remain pending. `docs/specs/0018-plugins.md` documents disposable
listener reproduction without interception or live installation at root and
`/aq/team`; paired browser qualification remains pending in the dashboard lane.
