# Undeliverable completions

A task may only be completed from a result that delivered something. Since
2026-12-07 every playbook completion of a task from a result (`work.complete`,
its replay after a lost answer, a run redriven after
`playbook.driver.recover`, and the merged-ancestry settlement) passes one
guard, in `complete_by_playbook`
(`crates/aq-server/src/profiled_execution/settlement/automatic/deliverable.rs`).
The guard holds the result when any required evidence is missing.

- A successful process outcome is required (`process_outcome_not_success`).
  An independently reviewed correction can supply its own acceptance evidence.
- Source-change results need a server-confirmed task ref (spec 0016 §5.2) or
  an import receipt bound to the same attempt, repository, and source base.
  `no_source_receipt` means the result supplied neither source path.
  `source_not_retained` means the reported import IDs supplied no matching
  retained source.
- AQ verifies the stopped attempt's effect ledger before completion
  (`effects_unknown` until quiescence is proven).
- Changed source needs publication or merge evidence
  (`delivery_evidence_missing`). A retained checkpoint equal to the lineage
  base has no source change to deliver.

## What a refusal does

- Nothing is sent to Graph and the attempt keeps its claim: the task stays
  `result_ready` with a hold explanation in `task.work`.
- `profiled_auto_settlements` has `disposition='held'` and
  `reason='delivery_result_not_deliverable'`; its `evidence` names the cause
  (`evidence->>'cause'`), the process outcome and the number of source
  receipts. A completion an earlier run prepared or possibly sent is held the
  same way and never sent.
- `delivery_decisions` records `decision='held'` and
  `reason='delivery_result_not_deliverable'`. A completion waiting on
  retention, effects, or delivery evidence keeps its original playbook
  intent pending for reconciliation. A failed process or a result with no
  source claim receives a final `stale_result` refusal.
- The server logs a warning with target `aq.delivery.finding` and
  `finding=delivery_result_not_deliverable`, naming the result, task,
  attempt and cause.

The supervisor or the owner decides what happens next. `work.return` still
sends the result back for rework.

Find the held results:

```sql
SELECT d.task_id, d.result_id, s.evidence->>'cause' AS cause, d.decided_at_ms
FROM delivery_decisions d
LEFT JOIN profiled_auto_settlements s ON s.report_id = d.result_id
WHERE d.decision = 'held' AND d.reason = 'delivery_result_not_deliverable'
ORDER BY d.decided_at_ms DESC;
```

## Audit completions made before the guard

[`undeliverable_completions.sql`](../../crates/aq-playbook-domain/src/delivery_decisions/undeliverable_completions.sql)
lists every task that an automatic or playbook settlement completed
(`profiled_auto_settlements.disposition='confirmed'`) from a result whose
process outcome was not `success`, or that had no source receipt. It only
reads, and it reopens nothing. Run it against the server's database:

```sh
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 \
  -f crates/aq-playbook-domain/src/delivery_decisions/undeliverable_completions.sql
```

Columns: `task_id`, `attempt_id`, `report_id`, `process_outcome`,
`source_receipts` (the number of `source_receipt_ids`), `pushed_head` (the
confirmed push, or null), `decided_by` (`playbook` for a delivery-playbook
completion), `delivery_decision` and `completed_at_ms`. In Rust the same query
is `aq_playbook_domain::delivery_decisions::undeliverable_completions`.

Use it to audit dashboard tasks 133950ee (result f02c5ec3) and 75b6bbd8
(result 2990e891) and the canaries e43b5172, 56407717 and 5dce1508.

## Reconcile desktop imports

1. Use `result.show` and `attempt.show` to pin the report and attempt. Pass
   each reported source receipt ID as `transfer_id` to `source.transfer.show`
   with the same `project_id`. A result's receipt ID is the import operation
   ID. The reply includes the transfer ID, import operation, state, dispatch
   intent, and any server receipt. Publication inspection covers results with
   a confirmed pushed task ref.
2. For `import_pending` with `dispatch_intent: true`, run
   `source.transfer.reconcile` with the same parameters. It looks up the
   original operation and verifies active retention before recording its
   receipt. Repeat the inspection and let the pending `work.complete` intent
   reconcile under its original operation ID. For a default-policy attempt
   outside the playbook, have the original worker replay its recorded result.
3. If the transfer is uploading or has no dispatch intent, ask the node
   operator to resume the original upload and finalization from the retained
   workspace. If both IDs return `not_found`, or reconciliation cannot prove
   the import, escalate with the project, attempt, desktop slot, report
   revision, and receipt ID. A receipt ID in the immutable result is a claim
   until the server verifies the corresponding import.

## Reopen a completed result with no retained source

An owner or full-access supervisor can submit `task.reopen` through the
command surface. Supply a fresh `operation_id`, the current completed task
version, the deciding report ID, and an audit reason. For example, send this
body to `POST /api/v1/commands/task.reopen` with the placeholders replaced.

```json
{
  "operation_id": "<new UUID>",
  "reason": "Recover completed work whose source was never retained",
  "params": {
    "project_id": "<project UUID>",
    "task_id": "<task UUID>",
    "expected_version": "<current task version>",
    "unretained_result_id": "<deciding report UUID>"
  }
}
```

AQ checks the original completion receipt, the absence of a live task claim
and retained or merged source, and the stopped attempt's effect ledger. It
records the fresh-start authorization with the actor, reason, original
attempt and operation ID alongside the versioned Graph intent. Graph owns
the reopen receipt. Use `operation.show` with the original operation ID after
an uncertain answer. Once Graph confirms, the task can start from the current
project source with the original completion and attempt history still on record.

## Review Marketplace I6b

The owner verified that task `876625aa-9d4c-47a0-85d2-a3b903ccbc73` landed.
Review Marketplace main at `ba68d769` contains `src/jobs/worker-errors.ts` and
its tests, and the owner reports 25/25 host CI checks passed for `4803b369`.
Keep that completion. Confirm the code and merge in Review Marketplace's
repository by running `git show ba68d769:src/jobs/worker-errors.ts` and checking
the merge or PR against the task. Inspect report
`b4280817-c979-475d-a87d-b35ff968b066` (revision `7f9826c3…`) and attempt
`912322c4-649a-50e4-a400-34c421f09d21`. Use
`fb400e07-6bca-4ab5-8fe9-3643a963fad1` as the receipt lookup value with that
project's ID. Follow the import procedure if a transfer exists. The server
backfills completed attempts from verified import, pushed ref, or exact merge
evidence and verifies effect quiescence independently. If evidence is missing
after the backfill, escalate the exact result and merge to the owner for
reconciliation. A missing import record calls for preserving the report and
its history, with the verified merge as the evidence of delivery.
