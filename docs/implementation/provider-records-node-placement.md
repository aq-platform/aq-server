# Provider records: node bundle placement

With `provider_records`, authenticated schema-3 control requests publish an
in-memory node bundle report for every sibling slot of the reporting machine.
Selection and the admission recheck use installed
catalog versions with matching verified archive digests, independently of the
template's harness pins. Empty or absent reports mean no eligible bundles,
including after a server restart. Desired bundles never establish eligibility.

Bundle failures and missing installations produce a work readiness refusal
naming the machine and CLI. Digests are not persisted and no migration is added.
Schema-3 control replies read provider records on every request and return the
catalog union for enabled records in the requesting node's machine scope.
Local endpoints also require an address for that node. Scope changes and provider
removal therefore apply on the next reply without restarting either process.
Schema-1 and schema-2 replies omit the desired set. The existing
`global.node_limits` Setting supplies `harness_fetch_timeout_ms` (default five
minutes) and `harness_max_bundle_bytes` (default 1 GiB), read on every reply.
Previously saved node limits gain those defaults without a migration.

The worker source pin is merged commit
`0342db018a654e005098aaa7bbf5714f969b56f8` (#247), including #246's empty-template
registration support. `scripts/check-worker-candidate.py` verifies the archive,
its Git archive identity, and the public and shared-session package sources.
The vendored harness catalog includes the worker's version-2 bundle recipes.
Startup validation accepts their exact references behind `provider_records`
while continuing to accept the catalog's version-1 image recipes.
The server retains its prerequisite's `aq-protocol =0.1.7` additive digest
contract; that source is byte-identical to the pinned worker revision. It does
not downgrade to 0.1.6.

The sandbox dependency remains `aq-admission =0.3.3`. The pinned worker's release
archive lacks the server's previously released shared-build-cache capability.
The vendored contract keeps that extension from release
`3e54e08a11b6b560c789220b5ed13032a0fc87de` while taking the worker's empty-template
validation and schema change. `vendor/admission-contract.json` records both
sources and the resulting file hashes. The existing conformance binary checks
the schema, file inventory, and shared-build-cache fixtures.

## Validation in the task sandbox

Builds used `CARGO_TARGET_DIR=/tmp/aq-target`; no build or Python cache directory
is retained in the workspace. The source diff was reviewed against main
`ce3f48291b979f58b774eafa869ab34cb6f4a813`.

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-selection --test selection --locked` | 61 passed, including bundled Antigravity with an empty template harness list and legacy template selection. |
| `cargo test -p aq-server --test it_native --features provider_records --locked -- native_placement::bundle` | 3 passed: verified digests and fetch-wait messages, admission fence report loss, and exact image/bundle startup recipe pins. |
| `cargo test -p aq-server --test it_native --features provider_records --locked -- native_placement::sandbox_registration` | 1 passed: registration accepts an empty template harness list. |
| `cargo test -p aq-server --test it_native --features provider_records --locked -- permit_fixture_conformance::` | 5 passed, including schema/source inventory, frozen transport and shared-build-cache compatibility. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo clippy -p aq-server --locked --features provider_records,recovery-test-support --lib --test it_native --test it_server -- -D warnings` | Passed. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |
| `cargo fmt --all --check` | Passed. |
| `python3 scripts/check-worker-candidate.py --revision` | Passed; reported `0342db018a654e005098aaa7bbf5714f969b56f8`. |
| `python3 scripts/test-worker-session-vendor.py` | 3 passed. |
| `python3 scripts/migration_catalog.py` | Passed; 274 migrations. No migration added. |
| `python3 scripts/build-budget.py` | Passed ceilings: 74 integration test binaries, aq-server below 150,000 lines. No workspace `origin/main`, so the history comparison was unavailable. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2: the workspace has no Git metadata. |

`DATABASE_URL` is unset; database-backed control/poll/work-view flows,
live worker execution and PR CI were not run. AQ supplied the integrated main
tree; this workspace has neither `.git` nor the optional `/aq/main` copy, so no
workspace fetch/merge could be performed. No commit, push or AQ result client
was used.

During setup, `cargo test -p aq-selection --test selection --locked -- placement:: antigravity::`
and the initial `cargo test -p aq-server --test it_native --features provider_records --locked --no-run`
exited 101 because vendoring required a lockfile update. The latter command
subsequently passed, as did the final locked test runs above. An initial
`cargo test -p aq-selection --test selection --offline` exited 101 because
`autocfg 1.5.1` was not cached; the online locked run passed. The final lockfile
adds only the dependencies required by the updated shared-session package.

## Delivery retry: parser checks after the worker pin update

The required `fmt and clippy` job also runs
`python3 scripts/test-observation-parsers.py`. Reproducing that command against
the retained tree failed (11 tests, 9 failures and 5 subtest errors): its
expected worker revision and both parser digests still described the previous
worker archive. The required worker revision changes the shared normalization
source, which contributes to both Claude and Codex parser identities.

The test fixtures now pin revision
`0342db018a654e005098aaa7bbf5714f969b56f8` and the parser digests computed from
that verified archive. The unchanged production example correctly reports
parser drift for both harnesses. Codex-only authorization tests use a qualified
Claude fixture or request the Codex check explicitly; qualification, rollback,
tamper rejection and fresh-observation checks remain covered. No production
parser authorization is added by these test fixtures.

`PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/test-observation-parsers.py`
now passes all 11 tests. Python caches and Rust build output stay under `/tmp`.

Retry checks (all Rust commands use `CARGO_TARGET_DIR=/tmp/aq-target`):

| Command | Retry outcome |
| --- | --- |
| `cargo fmt --all --check` | Passed. |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | Passed. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/check-worker-candidate.py --official` | Passed, worker revision `0342db018a654e005098aaa7bbf5714f969b56f8`. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/test-worker-session-vendor.py` | 3 passed. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/test-migration-catalog.py` | 2 passed. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/test-renumber-migrations.py` | 7 passed. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/check-session-contract.py` | Passed. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/check-playbook-source.py` | Passed, 544 files verified. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/check-lifecycle-contract.py` | Passed. |
| `python3 scripts/migration_catalog.py` | Passed, 274 migrations. |
| `python3 scripts/build-budget.py` | Passed ceilings, 74 test binaries and 144,713 server library lines; history comparison unavailable. |
| `python3 scripts/renumber-migrations.py --check` | Exit 2, no Git metadata. |
| `PYTHONPYCACHEPREFIX=/tmp/aq-pycache python3 scripts/check-workflow-keys.py` | Exit 1, PyYAML unavailable. `/usr/bin/python3` also lacks it; attempted installation could not run because Python has no pip. |
| `cargo test -p aq-selection --test selection --locked` | 61 passed, including bundle-based Antigravity selection and legacy template selection. |
| `cargo test -p aq-server --test it_native --features provider_records --locked -- native_placement::bundle` | 3 passed: verified bundle reports, fetch-wait/refusal messages, admission fence report loss, and image/bundle startup recipe pins. |
| `cargo test -p aq-server --test it_native --features provider_records --locked -- native_placement::sandbox_registration` | 1 passed, empty template harness set accepted. |
| `cargo test -p aq-server --test it_native --features provider_records --locked -- permit_fixture_conformance::` | 5 passed, including frozen transport, source pins and shared-build-cache compatibility. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed. |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed. |

The retry adds no migration or test target. The source diff was reviewed against
the sandbox's starting files. Database-backed control/poll/work-view flows,
live worker execution and external PR CI remain unrun. Git fetch/merge and a
history-based budget comparison remain unavailable because neither Git metadata
nor `/aq/main` is present. The runner supplied the integrated main tree.
