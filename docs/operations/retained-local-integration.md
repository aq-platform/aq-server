# Recover an unpublished local fast-forward result

For a project with a named main source and `fast_forward` publication, a fresh
worker admission retains the current remote ref. AQ's earlier publication head
and a warm follower cache cannot replace it. Fixed-source policies and retained
continuations keep their existing meaning.

After a definitive publication refusal, the project supervisor can use the
existing `task.retry` command with `fresh: true`, its current task version and
a stable operation UUID. Stop, source retention, quiescent effects and the
existing retry authorization must already hold. An uncertain publication still
requires observation/reconciliation; it cannot authorize an integration retry.

Before releasing the original attempt, AQ verifies and stores its exact binary
patch, base, head, source receipt, report revision, conclusion and original
criteria. The new attempt is a scoped integration of that retained implementation
on current main. It is the same Graph task, with one new attempt, rather than
another implementation task. Its required startup context includes the complete
base64 patch and its SHA-256. A changed task, missing patch, incompatible repository
or startup budget that cannot contain the input refuses admission. No patch is
silently truncated. A substantive conflict is reported as blocked by this one
integration attempt with its paths and original evidence.

Migration 0217 keeps the input immutable and permits one attempt binding for a
recovery operation. Replaying `task.retry` uses the existing owner journal and
release receipt. An integration that fails cannot automatically start another
attempt. The original report, source admission, source receipts and settlement
remain unchanged. Normal task completion still compares Graph's current content.

The integration result waits for an explicit CI receipt on its exact retained
head. The owner or project supervisor runs the applicable repository CI commands
against that head, then records the executed commands and exit codes:

```json
{
  "command": "result.integration.check",
  "params": {
    "project_id": "PROJECT_UUID",
    "report_id": "INTEGRATION_RESULT_UUID",
    "revision": "INTEGRATION_REPORT_DIGEST",
    "operation_id": "STABLE_CHECK_UUID",
    "head": "EXACT_RETAINED_INTEGRATION_COMMIT",
    "commands": [{"command": "repository CI command", "exit_code": 0}]
  }
}
```

This is an authenticated supervisor/owner attestation of executed CI, not a
worker claim or an automatic CI runner. Empty command lists are refused. Any
nonzero exit records a failed check; it cannot publish. The original required
checks are also retained. Replaying the identical receipt is idempotent; changing
its bytes conflicts. Keep the UUID and bytes on transport uncertainty.

After passed checks, the existing delivery owner publishes with the admitted
main commit as its compare-and-set lease and Git's fast-forward policy. If main
moves again, publication refuses. A lost acknowledgment remains indeterminate
under the existing dispatch fence; recovery never force-pushes or resends an
uncertain publication. The ordinary settlement path produces one completion
receipt. A CI receipt grants no independent human review or phase approval;
human-owned policies remain with their separate decision owner.
