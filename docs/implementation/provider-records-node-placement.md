# Provider records: node bundle placement

With `provider_records`, authenticated schema-3 control requests publish an
in-memory node bundle report for every sibling slot of the reporting machine.
Selection and the admission recheck use installed
catalog versions with matching verified archive digests, independently of the
template's harness pins. An explicit empty report means no bundles. Workers
that have not sent a schema-3 report retain per-template placement. A fence
cannot fall back to template evidence if its original selection used a bundle
report and that report was lost (for example after a server restart).

Bundle failures and missing installations produce a work readiness refusal
naming the machine and CLI. Digests are not persisted and no migration is added.
Desired-set derivation and machine-scope reconciliation remain in task 0685447d.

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
