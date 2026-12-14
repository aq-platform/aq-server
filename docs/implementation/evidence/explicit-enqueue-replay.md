# Explicit enqueue replay evidence

The runner supplied base `ee480b65b1221bd24c708286ee071a7c6782af4c`.
This sandbox has neither Git metadata nor the advertised `/aq/main` copy,
so the base commit cannot be independently checked here. The exact tested
Rust edits are identified by this SHA-256 manifest:

```text
ff9de6482fba72bc436a4885769b0ecae6153d813cac34a304a60ff2a6e93bb2  crates/aq-delivery/src/github/pulls/queue.rs
24d1baf96f76dc5269cd199f2ec491afef9f7b99413ad55de89f01157d132540  crates/aq-delivery/src/github/tests/pulls.rs
1cac41ce826996efa59ed7b418bc81f458500da68fbb8af550d71739a9efc3be  crates/aq-delivery/src/github/tests/pulls/enqueue.rs
48af84b3048394daaf3e65ca05204d7a1cc0b30ec8d9a2c286b6bc291523123c  crates/aq-server/tests/it_server/pull_request_interventions.rs
```

The manifest itself has SHA-256
`ef0d91566e3df32873cd86beeb0f4ae0e1fcc291a7e6d3f7eb05c1b117f33a57`.
`sha256sum -c /tmp/aq-tested-files.sha256` confirmed all four files unchanged
after the test runs. No commit or push was made.

## Change and receipt path

Explicit `Session::enqueue` validates the current PR head, draft state, open
state and queue support before mutation. Any existing entry goes through
confirmation instead of another enqueue mutation. When its `headCommit` is
null or a different merge-group SHA, a fresh REST PR detail must independently
confirm the requested PR number, exact source head, open state and non-draft
state. After an enqueue response without an exact source head, fresh queue
readback must also retain the original GraphQL PR identity. Missing evidence
returns an error and leaves the operation available for recovery.

The owner/global command continues to use the existing operation lock, request
digest and stable `command_audit` receipt. An uncertain call has no successful
receipt; replay confirms the visible entry, then records its durable receipt.
A successful receipt replays without forge calls. Permission mapping and the
automatic delivery `MergeTarget` path are preserved.

## Focused tests

Final Rust checks used:

```sh
export CARGO_HOME=/tmp/aq-cargo
export CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-delivery --locked --lib github::tests:: -- --nocapture
```

Exit 0: **134 passed, 0 failed**, including these new tests under
`github::tests::pulls::enqueue::`:

- `null_enqueue_head_reconciles_and_group_head_replay_does_not_mutate`
- `lost_enqueue_response_replays_existing_entry_without_second_mutation`
- `incomplete_proof_is_recoverable_and_existing_entry_never_mutates`
- `readback_refuses_changed_head_missing_entry_and_permissions`
- `existing_entry_with_changed_head_never_enqueues`
- `independent_readback_preserves_draft_and_closed_refusals`

Existing named checks also passed:

- `github::tests::pulls::enqueue_pins_the_head_in_the_github_mutation`
- `github::tests::pulls::enqueue_refuses_draft_closed_and_merged_before_mutation`
- `github::tests::pulls::enqueue_types_lookup_and_mutation_permission_refusals`
- `github::tests::commands::queue::automatic_enqueue_never_calls_the_operator_command`
- `github::tests::commands::queue::an_enqueue_reports_position_and_time_from_the_same_entry`

```sh
cargo test -p aq-server --locked --test it_server pull_request_interventions:: -- --nocapture
```

Exit 101: the binary compiled, but **all 7 tests failed during setup** with
`set DATABASE_URL via scripts/test-db: NotPresent`. This includes the new
`pull_request_interventions::enqueue_null_head_and_uncertain_response_recover_one_mutation_and_receipt`.
Its PG assertions (one mutation, recovery after lost response or unavailable
readback, one allowed audit receipt and later forge-free receipt replay) were
not exercised. Existing PG command assertions were not exercised either.

## Other checks

- `cargo fmt --all --check`: exit 0.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: exit 0.
- `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings`: exit 0.
- `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings`: exit 0.
- `python3 scripts/migration_catalog.py`: exit 0, catalog 280.
- `python3 scripts/build-budget.py`: exit 0, ceilings only (no `origin/main`);
  74 integration binaries against ceiling 75; aq-server 147327 library lines
  against ceiling 150000; aq-delivery 34973 library lines, target 40000.
- `python3 scripts/renumber-migrations.py --check`: unavailable; failed because
  this is not a Git repository. No migration changed.

The source diff was reviewed against the initially read sections. Git fetch,
merge and protected-main comparisons could not run without repository history.
PostgreSQL and CodeScene are unavailable; PG and feature-on runtime checks
remain for the required CI checks. The full workspace test suite was not run.
All forge exercises used deterministic local fixtures. No live queue mutation,
deployment or AQ task-state mutation was performed.
