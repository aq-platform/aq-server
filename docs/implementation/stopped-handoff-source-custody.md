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
