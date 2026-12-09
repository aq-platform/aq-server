# Owner publication inspection validation

Assignment: `c081a9b4-1ecc-5cd5-b193-8f1924d2debc`.

The supplied checkout already aligns the inspection handler and the registry:
`queries.rs` declares required UUID `repository_id` and optional UUID `after`
and `publication_operation_id`. The checked-in `commands.json` also includes
these fields. The empty slice in `catalog/results.rs` is the path-renaming
table, not the query declaration. No behavior change or deployment was needed
to establish this source alignment.

Added regression coverage:

- Registry forwarding with repository identity alone and with both optional
  filters, for the owner and the supported supervisor owner bridge. It checks
  GET without a body, the required/optional UUID schema, the published owner
  schema, and refusal of undeclared parameters.
- A retained publication request and refused outcome, inspected through
  `POST /api/v1/commands/result.publication.show` on the actual admin router.
  It checks the returned operation UUID, recorded status, diagnostic and
  reason, refuses a different repository, watches the configured Git socket
  for calls, and checks that no dispatch was created or outcome changed.
  The fixture is synthetic retained state, not a deployed publication.

## Deployed CLI attempt (2026-12-06 UTC)

The known retained result is the one documented in
[`retained-publication-recovery.md`](../operations/retained-publication-recovery.md).
Exact invocation:

```sh
/opt/aq/bin/aq run result.publication.show --param project_id=a22afccc-d61a-5f77-aef8-9fd73311c68a --param repository_id=97a459e3-e35f-5af0-85c0-1c095b50519c --param report_id=68d19730-4db8-4668-855b-d3e9572d5050 --param revision=f4b26ac1956b58997c0faca587f675453b20c9fb127da61dbf701b038f2b7b19 --json
```

Exit code **14**. The deployed response reported `schema_version: 1`,
`error.code: not_available`, `error.effect: not_applied`, and
`error.message: This command has no route for this principal.` Its operation
ID was `092cdd3f-88f7-4b02-a4a2-ae5b1c739422`, request ID
`3a34b4f9-bde2-4354-aa64-232944af76ed`. These are IDs of the refused
inspection, not publication identities. `/opt/aq/bin/aq commands` exited 0
and identified the sandbox principal as `agent`; it exposes retained-result
review reads but no publication inspection route.

That agent-principal attempt did not obtain a deployed publication record.
The subsequent owner readback below supplies the deployed evidence. No
publication, reconciliation, redispatch, commit or push was performed by the
agent.

## Owner qualification (2026-12-07 UTC)

The owner subsequently confirmed successful live owner CLI readback against
the same retained project, repository, report and revision named in the exact
invocation above. Task comment `fc2adb55-57a6-5ac3-9a81-08c4376c6b29`
(2026-12-07 12:51:21 UTC) records:

- Publication operation: `0044680a-805d-8388-b174-958893eb0712`.
- Recorded status: `refused`; reason: `unreachable`; diagnostic:
  `remote_rejected`.
- The inspection did not request redispatch or reconciliation.

This is owner-reported deployed evidence, not a successful replay by this
sandbox's agent principal. Live supervisor-principal readback remains
unverified; the supported scoped supervisor bridge is covered by the registry
forwarding test.

Task comment `4e579eec-2918-55e2-9dfe-ba8ece1bb636`
(2026-12-07 16:03:10 UTC) also confirms PostgreSQL qualification of
`owner_publication_command_reads_retained_outcome_only_for_its_repository`
at commit `7d2527b57edfac08d807f55fb888a62b7b4e0f1b` in the
[merge CI shard](https://github.com/aq-platform/aq-server/actions/runs/47846338684/job/146742317337).
The test passed the retained owner-command identity/outcome assertions,
other-repository refusal, unchanged recorded effects and zero publisher
requests. This CI result supersedes the earlier local database limitation as
qualification evidence; it does not mean the database test ran in this sandbox.

## Earlier local checks (2026-12-06 UTC)

Rust build output is under `/tmp/aq-target`; subsequent Cargo downloads and
caches are under `/tmp/aq-cargo`.

- `cargo test -p aq-command-registry --locked`: passed, 34 unit tests and
  zero doctests.
- `cargo test -p aq-server --locked --test it_profiled -- owner_publication_command_reads_retained_outcome_only_for_its_repository`:
  compiled successfully; exit 101, one test failed during fixture setup at
  `test_support.rs:222` with `set DATABASE_URL via scripts/test-db: NotPresent`.
  The command/identity/outcome, repository isolation and no-dispatch assertions
  could not execute. This is not a passing database-backed check.
- `cargo fmt --all --check`: passed.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed,
  exit 0.
- `python3 scripts/migration_catalog.py`: passed, 219 migrations.
- `python3 scripts/build-budget.py`: passed ceilings (74 test binaries,
  aq-server 117196 library lines); no `origin/main` comparison was available.
- `python3 scripts/renumber-migrations.py --check`: exit 2, cannot find a Git
  repository for `git merge-base HEAD origin/main`. The workspace has no
  `.git`, and `/aq/main` is absent; fetching/merging main is unavailable.

The sandbox has no configured `DATABASE_URL` or PostgreSQL binaries. The
database-backed fixture must execute in a PostgreSQL-equipped check environment.
An optional attempt to prepare temporary PostgreSQL packages using
`apt-get -o Dir::State::lists=/tmp/aq-pg-apt/lists -o Dir::Cache=/tmp/aq-pg-apt -o Dir::Cache::archives=/tmp/aq-pg-apt/archives update`
failed with exit 100 (`setgroups`/`seteuid` not permitted); no PostgreSQL service
was installed or started. CodeScene and unrelated feature-on qualifications
were not run.

## Supplied-tree verification (2026-12-08 UTC)

The handler, query declaration, published catalog and retained regression tests
were inspected again. They already implement the assigned repository-scoped
read; this attempt changes only this evidence record. The two owner comments
above were read with `/opt/aq/bin/aq comment list --json --limit 10` (exit 0).

Local commands and outcomes:

- `cargo test -p aq-command-registry --locked`: exit 0, 40 unit tests passed,
  zero doctests, including owner and scoped supervisor publication forwarding.
- `cargo test -p aq-command-registry --locked --no-default-features`: exit 101,
  35 passed and one failed. Publication inspection forwarding passed; the
  unrelated `global_supervisor_tools_are_owner_and_supervisor_only` test panicked
  at `src/tests.rs:1188` by unwrapping a missing supervisor route. No Rust source
  was changed in this attempt, and this out-of-scope failure was left unchanged.
- `cargo fmt --all --check`: exit 0.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: exit 0.
- `python3 scripts/migration_catalog.py`: exit 0, 240 migrations.
- `python3 scripts/build-budget.py`: exit 0, ceilings passed (74 test binaries,
  aq-server 131305 library lines); no main-history comparison was available.
- `python3 scripts/renumber-migrations.py --check`: exit 2 because the workspace
  has no Git repository. Fetch/merge and comparison to `/aq/main` are unavailable
  here; `/aq/main` is absent.

Build output is under `/tmp/aq-target`, with subsequent Cargo caches under
`/tmp/aq-cargo`. No database test or deployed publication command was rerun:
`DATABASE_URL` is unset, PostgreSQL is unavailable and the scoped agent command
list does not authorize the owner inspection route. PostgreSQL and deployed
owner qualification rely on the attributed owner evidence above. Live
supervisor readback and CodeScene remain unverified. No Rust source, test,
catalog or build-budget change was necessary; unrelated feature variants were
not run. The documentation diff was reviewed against a pre-edit copy because
Git history is unavailable.
