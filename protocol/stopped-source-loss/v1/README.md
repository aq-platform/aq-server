# Guarded stopped-source-loss disposition

`attempt.dispose_source_loss` is an owner/project-supervisor operation with
`attempt_id`, `operation_id`, `reason`, and `custody_operation_id`. It ends the
stopped attempt's lineage and permits fresh admission only when source absence
and reconciled effects are established. Ordinary `attempt.abandon` retains its
explicit, unguarded semantics.

The enrolled worker custodian first inventories **all** worktrees, sandbox and
copy-back material, and local checkpoints belonging to the launch. It posts to
`/v1/worker/profiled/source-custody` using its node credential:

- `operation_id`: immutable report identity; exact retries replay.
- `binding`: the complete original launch binding.
- `boot_id`: the enrolled custodian's current boot.
- `stop_receipt_digest`: the exact server-recorded Stopped receipt digest.
- `observed_at_ms`: inventory time, at or after the verified stop.
- `worktree_present`, `sandbox_present`, `checkpoints_present`: required booleans.

A failed, incomplete or ambiguous inspection must not report absence. Preserve
material and follow worker recovery when any category is present. Slot freedom,
a restart, a failed push and an owner assertion are not source absence proofs.
The server accepts only the assigned enrolled node, matching launch and stop,
current boot, and observations at most 60 seconds old. New observations must
have a strictly newer inventory time; delayed reports cannot supersede newer
material evidence. Delegated agent permits
cannot write custody reports. The command consumes only the latest report and
rechecks its age, enrollment and boot under the attempt fence.

Effects reconcile from the attempt's complete Graph/mail ledger independently:
that fact survives a source refusal. In-flight, unknown or inconsistent effects
refuse disposal. Retained source, checkpoint transfers (including rejected
transfers with staged material or dispatch intent), pushed results, linked input
exports, protected owner decisions and pending publication also refuse. Finally,
central aq-git must positively report the granted task ref absent; the original
Git grant and configured central service are required. An unchanged
input ref is still recoverable and an unavailable service proves nothing. No
source files, refs or transfer records are deleted by this operation.

The existing immutable stopped-disposition receipt includes `source_loss`
evidence naming the local observation, central ref absence and effect verdict.
Its insertion and task claim release commit together. An exact retry replays the
receipt without requiring still-live custody evidence; another operation or
custody identity conflicts. The next admission sees a fresh lineage only after
that transaction commits. This API does not complete the Graph task or publish.
