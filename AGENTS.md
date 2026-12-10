# aq-server agent guide

Development setup, the stack and the test database are described in
[`docs/development.md`](docs/development.md). AQ task sessions also get the
project notes in [`.aq/PRIME.md`](.aq/PRIME.md).

## Build health

These are owner requirements (2026-11-05). By November 2026 builds had become
the bottleneck: an edit followed by one test rerun took 127 s, CI ran 269 test
binaries one after another, and the update lifecycle job took 36 min. No build
budget existed, so each change that made things a little slower was locally
reasonable (retrospective W72). The rules below keep that from happening
again. Follow them in interactive sessions and in AQ task sessions.

### Interactive builds

- **Incremental.** The dev and test profiles are incremental (`Cargo.toml`).
  Rebuilding one aq-server test binary after an edit takes about 16 s, against
  127 s without incremental. Do not export `CARGO_INCREMENTAL=0` in an
  interactive session. Switching between incremental and non-incremental
  builds rebuilds the workspace crates, so stay on one setting per target
  directory. CI and one-shot builds set `CARGO_INCREMENTAL=0` themselves.
- **Disk cost.** `target/debug/incremental` reaches about 2.5 GB after one
  test binary and about 12 GB after all of them. When disk is short, delete
  your own `target/debug/incremental`. Never touch another worktree's target.
- **Private target directory per worktree.** Each worktree builds into its
  own `CARGO_TARGET_DIR` (the default `./target`, or a path only that worktree
  uses). Never share a target directory across worktrees or branches. Worktrees
  produce identical artifact hashes and cargo judges freshness by mtime, so a
  shared target links another tree's code into your tests and their green
  result means nothing (retrospective W67).
- **Do not alternate `cargo build` and `cargo test` without a reason.**
  aq-server is its own dev-dependency with `test-support` enabled, so
  `cargo build` and `cargo test` compile two different aq-server libraries,
  each a full build of the largest crate. Iterate with `cargo nextest run` or
  `cargo test` for the test binary you are working on. Run `cargo build` only
  when you need the server binary itself, and `cargo clippy` once at the end.
- **Test one binary, or one module of it, while iterating** (see "Running a
  subset" below). Run the full suite
  (`cargo nextest run --workspace --locked --no-fail-fast`) only when the task
  needs it. See [`docs/development.md`](docs/development.md#tests).
- **Builds and tests run without a time limit.** Do not wrap `cargo` in
  `timeout`. A first build of a large crate can take a long time on a busy
  machine, so let it finish. If a test truly hangs, say so in your result with
  the command and how long you waited.

### Tests

- **aq-server integration tests are eight domain binaries.** Each is
  `crates/aq-server/tests/<group>/main.rs` (declared in `Cargo.toml`, which
  sets `autotests = false`), and each module in it was its own test binary
  before 2026-11-05, so a test is named `<module>::<test>`:

  | Binary | Modules |
  | --- | --- |
  | `it_profiled` | `profiled_*`, `profile_*`, `replacement_*`, `source_retention`, `stopped_dispositions`, `terminal_retention`, `lifecycle_artifacts` |
  | `it_native` | `native_*`, `never_granted`, `granted_closure`, `delegated_permit*`, `permit_fixture_conformance`, `scoped_presence_inventory`, `subscription_refresh` |
  | `it_phase` | `phase_*`, `terminal_tail` |
  | `it_schema` | `schema*`, `store`, `migration_catalog`, `*_migration`, `row_retention` |
  | `it_playbook` | `playbook_*`, `project_bindings`, `repository_onboarding`, `real_*`, `actual_*`, `codex_*` |
  | `it_dashboard` | `dashboard_*`, `human_*`, `supervisor_*`, `central_sessions`, `session_inspection`, `terminal_output_poll`, `terminal_store`, `notification_*` |
  | `it_access` | `agent_access`, `messaging`, `graph_mutations`, `intelligence`, `scheduling_reads`, `worker_*`, `observation*`, `stall_ladder`, `image_labels` |
  | `it_server` | `authz`, `cli`, `config`, `enrollment`, `execution`, `health`, `host_control`, `identity`, `readiness`, `updates` |

  `tests/common` is compiled once per binary (`main.rs` declares it; modules
  write `use crate::common;`). A module's own submodules live in a directory
  next to it, for example `tests/it_profiled/profiled_results/`.
- **New integration tests go into an existing test binary.** Add a test
  function to the closest module, or a new module file listed in that
  binary's `main.rs`. Do not add a test target: each one is another executable
  that links the whole aq-server library and all its dependencies. CI rejects
  an increase in the number of test binaries (see the budgets below), and
  `scripts/build-budget.py` also rejects a `tests/*.rs` file that no target
  builds (with `autotests = false` it would silently never run).
- **Process-wide serialization needs a nextest test group.** CI runs each test
  in its own process, so a `static` mutex in `tests/common` serializes nothing
  across tests. If tests must not run concurrently, add them to a test group in
  `.config/nextest.toml`. An in-process gate is still needed for plain
  `cargo test`. Two groups exist. `selection-fixture` holds every test that
  builds a selection fixture; the fixture gate panics under nextest for a test
  outside it, so a new fixture test must be added to its filter.
  `fresh-migrations` holds the `store::*_tests` unit tests. Fresh test-database
  migrations are also serialized across processes by an advisory lock
  (`test_support::migration_slot`), because concurrent fresh migrations
  overflow PostgreSQL's shared lock table (error 53200).
- **Doctests** are not run by nextest. CI runs `cargo test --workspace --doc`.
- **Process-wide state is shared by a whole group under `cargo test`.** The
  modules of one binary run as threads of one process, so a `static`, an
  environment variable or a process-wide limit in the library is shared by
  every module of the binary, not just one file's tests. Do not set
  environment variables from a test.

### Running a subset

Prefix filters with the module (the former binary). With nextest:

```sh
cargo nextest run -p aq-server --test it_profiled                 # one binary
cargo nextest run -p aq-server --test it_profiled -E 'test(/^profiled_results::/)'   # one module
cargo nextest run -p aq-server -E 'binary(it_profiled) & test(/^profiled_results::settlement_owner39::/)'
cargo nextest run -p aq-server --test it_dashboard dashboard_actions::session_message_send   # substring filter
```

With `cargo test` (libtest filters are substrings of `<module>::<test>`; add
`--exact` for one full name):

```sh
cargo test -p aq-server --test it_profiled -- profiled_results::
cargo test -p aq-server --test it_schema -- store::migrations_are_idempotent --exact
```

A substring such as `config::` also matches `profiled_config::...` in another
module, so anchor module filters with nextest's `test(/^module::/)` when that
matters.

### Adding a migration

Migrations in `crates/aq-server/migrations/` are numbered without gaps
(`python3 scripts/migration_catalog.py` checks them; see
[`docs/development.md`](docs/development.md#database-migrations)). When
another PR has taken your number, do not renumber by hand: after
`git fetch origin` and merging `origin/main`, run
`python3 scripts/renumber-migrations.py`. It renames the migrations your
branch adds to follow main's newest one and rewrites the number where your
branch wrote it (`value='N'`, `supported >= N`, `COUNTS_N`, `PRIORS_N`,
`*_FORMAT N`, `const FORMAT: u32 = N;`, `migration N`). `--check` only reports and exits 1 when
renumbering is needed. Its test is `python3 scripts/test-renumber-migrations.py`.
CI ran against an older main, so run `python3 scripts/renumber-migrations.py --check`
again right before merging (after `git fetch`). For delivered task results the
host can do this itself: host catalog 2.10.0's `branch.renumber_migrations`
merges main into the task branch, runs main's copy of the script, commits and
re-publishes, when the delivery playbook asks for it
([`docs/implementation/delivery-migration-renumber-rule.md`](docs/implementation/delivery-migration-renumber-rule.md)).

### Budgets

`build-budget.toml` holds ceilings, and `scripts/build-budget.py` (CI lint job)
compares this tree with `origin/main`: the test binary count and each ratcheted
crate's lib lines may not be higher than on main.

| Budget | Recorded 2026-11-05 | Rule |
| --- | --- | --- |
| Integration test binaries in the workspace | 81 (204 before aq-server's tests were grouped) | May only go down. |
| Lines in one crate's lib (`src/`, minus bin targets) | target 40,000 | No crate lib may grow past the target. |
| aq-server lib lines | 109,000 (ratchet; 105,727 by 2026-11-15, then raised to 107,000, temporarily, see `build-budget.toml`) | Over the target while it is split into crates. May only go down. |

- Check locally with `python3 scripts/build-budget.py` (after `git fetch`).
- **When a number goes down**, nothing to do: main's lower value is the next
  limit. Pull requests do not edit `build-budget.toml` to keep a gain, so two
  pull requests never conflict on it.
- **Raising a number** needs an explicit edit of `build-budget.toml` in its own
  commit, a reason in the commit message, and the owner's review. Prefer
  moving code into another crate or tests into an existing binary.

### CI wall time

| Job | Budget |
| --- | --- |
| `tests` | 10 min |
| `fmt and clippy` | 10 min |
| Each image or smoke job (`smoke`, `execution-smoke`, `recovery-smoke`, `update-lifecycle`) | 15 min |
| Whole workflow (critical path, push to last green job) | 20 min |

**The server selects merge-queue tests from the combined diff against protected main.** Operations Markdown changes skip Rust and image suites. Changes confined to named integration-test directories run those domain binaries and the feature configurations. Delivery and supervisor inbox changes in the paths listed in `scripts/ci-scope.py` run all Rust suites and skip the four image and lifecycle exercises. Mixed changes take the broader scope. Unknown paths, deleted files, and changes to CI or shared fixtures get full queue coverage. Pull requests keep the fast gate. Manual CI runs always exercise the full suite. A push to main runs only what the merge queue did not run on that exact commit (`queue_left` in `scripts/ci-scope.py`), so the deploy does not wait for the same tests twice: nothing after a full queue run, the four image and lifecycle exercises after a queue run that skipped only those. After any other scoped queue run, or when the queue run cannot be read, the push runs everything. Run affected tests locally before handing off.

The `tests` check is a fan-out of jobs in `ci.yml`, and the `tests` job at the
end is the one aggregate check (it fails unless every job below succeeded):

| Job | What it does | Measured |
| --- | --- | --- |
| `tests (build archive)` | `cargo nextest archive --workspace`, uploaded once | 5m39s |
| `tests (shard i/6)` x 6 | the archive on its own runner and PostgreSQL (tmpfs), `--partition hash:i/6` | 2m37s to 3m46s |
| `tests (feature-on runs)` | the `test-verifier` and `recovery-test-support` runs (own build) | 3m22s |
| `tests (doctests)` | `cargo test --workspace --doc` | 3m21s |

Before the split the single job took 17m51s. Measured locally on 24 cores
(not CI): the workspace archive holds 2511 tests and is 1.0 GB, and the six
hash shards list 405, 430, 453, 403, 419 and 401 tests (sum 2511, so the same
set as the unsharded run). Measured in CI on 2026-11-19 (PR #192): `tests` takes 9m25s (build 5m39s plus the slowest shard, 3m46s), down from 17m51s. Wall time of `tests` is the build
job plus the slowest shard (or the feature-on job, if it is longer). The six named shard jobs share services and steps in `ci.yml`. Each starts only after the archive succeeds. A merge group restricted to integration test binaries with at most 300 archived tests uses the first two jobs and partitions the entire archive in two. Larger archives and protected main use all six. Keep the required job names, active partitions and aggregate coverage check in sync.

`timeout-minutes` in `ci.yml` is a hang guard, not the budget. A job that goes
over budget on main is a defect, not a fact of life. Open a task the same day
with the measured times from the run and the cause. Until the job is back under
budget, do not add work to it. Fix it with caching, parallelism (nextest test
groups, splitting a job), consolidating test binaries or a cheaper fixture, not
by raising the budget. Raising a budget needs the owner's review, as for
`build-budget.toml`.

### Docker images

- **No shared cargo target cache without the touch step.** A Dockerfile whose
  `RUN --mount=type=cache,...,target=/build/target` cache is shared across
  trees (the default cache id is shared by every branch on the host) must run
  `find crates vendor protocol -type f -exec touch {} +` in the same `RUN` as
  `cargo build`. The alternative is a cache id unique to the exact source, as
  `Dockerfile.worker` keys its cache by the verified archive digest. Without
  either, cargo's mtime check reuses another branch's build. 458f682d hit this,
  and `cargo clean -p` of the workspace crates missed the `vendor/` path crates.
  A third way, which rebuilds only the crates whose inputs changed, is
  `scripts/content-mtimes.py` in the same `RUN`, as in
  `Dockerfile.supervisor-host`. It needs a cache id that only builds running
  the script use (change the id when the scheme changes), and it clears that
  target cache, and only it, when the cache is ahead of the clock;
  `python3 scripts/test-content-mtimes.py` checks it against real cargo.
  MS1 release builds use a cache id that `scripts/supervisor-release-cache.py`
  derives from the toolchain, features, build recipe and scheme
  ([`docs/operations/supervisor-release-cache.md`](docs/operations/supervisor-release-cache.md)).
  Never name an `aq-supervisor-host-protected-*` id in a Dockerfile: those
  caches are for protected main builds only.
- **Release-only settings stay out of CI images.** ThinLTO and opt-level 3
  live only in `[profile.release]`. CI, smoke and test images build with
  `--build-arg CARGO_PROFILE=ci-image`: no LTO, workspace crates at
  opt-level 0, dependencies at 1. On a 4-vCPU runner only the optimization
  level changes build time. Dropping LTO alone saved nothing (796 s against
  793 s for a cold aq-server build); this profile takes 445 s. The smoke and
  lifecycle scripts build it by default (`AQ_IMAGE_CARGO_PROFILE` overrides
  it). `release.yml` builds `release`. A new CI-only image build must pass the
  CI profile too. Measure build changes on 4 cores
  (`taskset -c 0-3 cargo build -j 4`), not on a 24-core desktop.
