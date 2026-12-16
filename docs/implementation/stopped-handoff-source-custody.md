# Stopped handoff source custody

A handoff's changed-file list describes sandbox copy-back, not central source
retention. The pinned worker's `aq-handoff-note::handoff_note` constructs that
claim before its checkpoint, push or upload. Only a confirmed source receipt or
verified task-ref push proves that the copied files survived in central custody.

Two server paths made a missing receipt an unbounded hold:

- `settlement::replacement_facts` excluded a cancelled result unless an owner
  retry or delivery rework had already authorized it, even when its stop was
  verified. Its source and effect facts could therefore remain unknown.
- Recovery kept rescheduling a missing source receipt, while stopped-hold expiry
  intentionally excluded every attempt with a result. Neither path could record
  terminal source loss for a handoff with no receipt.

Cancelled, verified stopped reports now permit fact reconciliation. The installed
delivery owner also checks interrupted results against a five-minute window from
original report receipt time, independent of the ordinary delivery hold watch.
Real source receipts take precedence. If source is still unproven, the complete
effect ledger is quiescent and no publication or owner decision protects the
attempt, the server atomically records `source_unavailable`, links its evidence
to the exact report and stop, and abandons the old lineage. It does not invent a
retained-source receipt, complete the task, delete the workspace or reuse its
unproven partial work. Pending imports, unsettled effects and owner gates retain
their existing protections. If those protections prevent terminal release after
the source deadline, recovery escalates to the project supervisor with an
explicit `source_unavailable` observation instead of continuing to assign the
missing evidence to the worker.

The regression fixtures exercise the worker/server report boundary with copied
changed files and no source receipt, including cancellation, a new node boot,
deadline boundaries, replay, late receipt recovery and absent effect evidence.
They do not run a worker sandbox. The affected production node journals are not
available here, so this change does not diagnose their individual capture errors.

## PostgreSQL rework

The retained candidate reproduced all three reported CI failures on disposable
PostgreSQL 15.19: `cargo test -p aq-server --test it_profiled --locked --
result_facts:: --nocapture` passed seven tests and failed cancellation expiry,
late confirmation and node-restart expiry.

The cancellation expiry reached the guarded settlement insert, but the
disposition transaction had never established the automatic settlement owner.
PostgreSQL refused it with `automatic settlement owner required`; the whole
transaction rolled back, leaving the claim held with no terminal evidence.
Source expiry now establishes that owner immediately before recording the
evidence, in the same transaction as abandonment and claim release. The SQL
guards remain intact.

The other two failures were fixture errors. The task-ref helper cleared the
late confirmation's claimed receipt before recording the immutable report;
the fixture now supplies it through the helper's receipt argument. The restart
fixture changed only the top-level boot ID, violating native incarnation
metadata consistency. It now assigns the running attempt a slot, retains its
original registration, registers a new boot through the production registration
API, and recovers the historical stop and report afterwards. It checks that
the new boot differs from the report's boot. No native incarnation guard or
migration was changed.

After rework, the same command passes all ten result-facts tests on PostgreSQL,
including all three previously failing cases. These assert the deadline
boundary, terminal evidence and claim release, late source retention, and
continued protection when the effect ledger is absent.

The restart fixture also covers a confirmed receipt arriving after the report:
`node_restart_handoff_keeps_a_late_confirmed_source_receipt`. Both retention
cases assert the exact import receipt identity, rather than only the retention
kind. Both source-loss cases assert that terminal evidence carries the report's
exact stop receipt and original reconcile deadline.

## Supplied-tree validation (2026-12-13)

On disposable PostgreSQL 15.19 (Debian 15.19-0+deb12u1), with
`CARGO_TARGET_DIR=/tmp/aq-target` and `DATABASE_URL` set to the loopback test
database, this command passed 11 tests with no failures:

```sh
cargo test -p aq-server --test it_profiled --locked -- result_facts:: --nocapture
```

This includes the three previously failing cases:

- `cancelled_dirty_handoff_records_terminal_source_unavailable_at_deadline`
- `cancelled_handoff_keeps_a_late_confirmed_source_receipt`
- `node_restart_dirty_handoff_records_terminal_source_unavailable_at_deadline`

An initial invocation without `DATABASE_URL` failed all 11 at database setup;
the successful run above used the disposable database. A clone of the migrated
test template had 280 distinct `schema_migrations` rows, covering 1 through 280,
`meta.state_format_version=280`, all five entries 273 through 277, and an enabled
`native_incarnation_guard` trigger. `python3 scripts/migration_catalog.py`
also returned 280. No migrations or incarnation guards were edited.

The runner identifies the supplied tree as retained candidate
`25d67d9d2e11eb1634216daadb72fbc76e34bfec` integrated with main
`ee480b65b1221bd24c708286ee071a7c6782af4c`. This sandbox has neither Git
metadata nor `/aq/main`, so the ancestry of published PR #742 head
`5ad222a11cf291848f3d759b3206d4c14901f565` and the combined tree cannot be
independently verified here. These checks validate the supplied files, not a
newly published commit. No commit, push, PR update or enqueue was performed.

Additional checks on the same supplied source tree:

| Command | Outcome |
| --- | --- |
| `cargo test -p aq-server --test it_profiled --locked` | 471 passed, zero failed, four ignored |
| `cargo test -p aq-server --test it_schema --locked -- migration_catalog:: --nocapture` | Eight passed, zero failed |
| `cargo test -p aq-server --locked --features recovery-test-support --test it_server -- execution::` | 32 passed, zero failed |
| `cargo test -p aq-server --locked --features recovery-test-support --test it_server -- readiness::` | Six passed, zero failed |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed |
| `cargo clippy -p aq-server --locked --features recovery-test-support --lib --test it_server -- -D warnings` | Passed |
| `cargo clippy -p aq-updater --all-targets --locked --features test-verifier -- -D warnings` | Passed |
| `python3 scripts/build-budget.py` | Ceilings passed: 74 test binaries (limit 75), aq-server 147516 lines (limit 150000); comparison with main unavailable |
| `python3 scripts/renumber-migrations.py --check` | Could not compare: no Git repository or `origin/main` |

The four ignored profiled tests require an explicitly pinned Graph binary or
retained aq-git/Git 2.56.0 executables. The other integration binaries and
CodeScene were not run. Tests use real PostgreSQL; the ownership-only launch
shim needed by this sandbox's unprivileged root UID mapping applies only to
the disposable PostgreSQL processes. It does not change SQL guards or server
code. PostgreSQL packages, database data, build artifacts and test logs stayed
under `/tmp`.
