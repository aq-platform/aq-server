# Deployment name validation

This sandbox has no Git metadata or `/aq/main` baseline, no Docker executable,
and no `DATABASE_URL`. No live host was changed. No commits, pushes, result-client
submissions or cross-project ticket mutations were made.

The source change removes the milestone token from active script filenames,
workflow artifact names, current documentation, default execution environment
names, test fixtures and comments. Existing host names remain selectable through
configuration; fleet prefixes and stored platform identities retain compatibility.
See [deployment-name-audit.md](deployment-name-audit.md) for the owner's decision,
operator settings, remaining-use inventory and cross-project filing limitation.

## Commands and outcomes

- `aq comment list --json --limit 20` — returned the owner decision dated
  2026-12-11, comment `6029308d-d844-4f8c-8769-e33a65e1259f`.
- `aq whoami` — confirms only `task.create.subtask` in this project's task
  subtree; there is no cross-project task creation grant.

Python test dependencies were installed under `/tmp/aq-test-deps`; test caches
were disabled. Rust output is under `/tmp/aq-target`. The commands below use:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
export PYTHONDONTWRITEBYTECODE=1
export PYTHONPATH=/tmp/aq-test-deps
```

- `python3 -m pytest -q -p no:cacheprovider scripts/test-deploy.py scripts/test-repin-project.py scripts/test-deployment-names.py scripts/test-release-pair.py scripts/test-release-images.py scripts/test-repin-template.py scripts/test-supervisor-service-manager.py scripts/test-supervisor-recovery.py scripts/test-dev-stack.py scripts/test-bind-project.py scripts/test-supervisor-release-cache.py`
  — passed: 165 tests and 69 subtests. Includes old-host apply/rollback,
  repin targets/volume, demo Compose project/state/image, scoped fleet names,
  material identities and fetching older protected release receipts.
- `python3 -m pytest -q -p no:cacheprovider scripts/test-deployment-names.py`
  — passed: all 6 compatibility tests after adding the final configurable
  environment identity for existing stored profiles.
- `cargo test -p aq-profiles --lib --locked` — passed: 46 tests, including
  equality of platform text for the new identity and the stored compatibility alias.
- `python3 scripts/check-deployment-names.py` — passed: 171 files inventoried,
  every retained use and matching filename has a reason.
- `python3 scripts/check-workflow-keys.py` — passed, exit 0.
- `bash -n scripts/demo.sh scripts/stats.sh scripts/dev-init-volumes.sh`
  — passed, exit 0.
- `cargo fmt --all --check` — passed after formatting the profile test.
- `python3 scripts/migration_catalog.py` — passed: 272 migrations.
- `python3 scripts/build-budget.py` — passed in ceilings-only mode:
  74 integration binaries (limit 75); server library 143774 lines (limit 150000).
  Comparison against main was unavailable. `build-budget.toml` is unchanged.
- `python3 scripts/renumber-migrations.py --check` — unavailable, exit 2:
  cannot compute `git merge-base HEAD origin/main` without Git metadata.
- `git fetch origin main` — unavailable, exit 128: not a Git repository.
- `git diff --stat` — unavailable, exit 129: not a Git repository, and the
  advertised `/aq/main` copy is absent. Reviewed the changed source and focused
  before/after diffs of the release reader, workflow wiring, profile alias test
  and configurable profile environment.
  A complete diff against the supplied revision could not be produced here.

The initial compatibility run had 70 passing tests and one test-fixture failure
because `HOME` was absent. The fixture now supplies its login path explicitly;
the full focused run above passes. The initial formatting check reported the
shortened profile environment list; formatting was applied and rechecked.

- `cargo clippy --workspace --all-targets --locked -- -D warnings` — passed,
  exit 0, in 12m11s.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`
  — passed, in 3m09s.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`
  — passed, exit 0, in 25.76s.

## Remaining verification

Database-backed server integration tests, real Docker deploy/smoke execution and
external CI status cannot be verified in this sandbox. The four other-project
tickets are not filed because the scoped AQ grant permits subtasks only in this
project's task subtree. These limitations do not establish a green CI result.
