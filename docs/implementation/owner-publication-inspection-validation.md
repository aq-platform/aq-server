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

Consequently no successful deployed owner readback, original publication
identity or deployed recorded outcome was obtained. Owner/supervisor readback
on a deployed build remains an acceptance limitation. No publication,
reconciliation, redispatch, commit or push was performed.

## Local checks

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
