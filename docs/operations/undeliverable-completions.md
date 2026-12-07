# Undeliverable completions

A task may only be completed from a result that delivered something. Since
2026-12-07 every playbook completion of a task from a result (`work.complete`,
its replay after a lost answer, a run redriven after
`playbook.driver.recover`, and the merged-ancestry settlement) passes one
guard, in `complete_by_playbook`
(`crates/aq-server/src/profiled_execution/settlement/automatic/deliverable.rs`).
The guard refuses the result when:

- its process outcome (`outcome` in the report) is not `success`
  (cause `process_outcome_not_success`), or
- the task's outcome contract expects a source change
  (`source_change_reviewed`, today every task) and the result has no source
  receipt: `source_receipt_ids` is empty and the server confirmed no push of
  the attempt's task ref (`delivery_pushed_results.head`, spec 0016
  section 5.2) (cause `no_source_receipt`).

A delivery-enrolled attempt names its source by its pushed task ref, not by
`source_receipt_ids` (spec 0016 section 5.2), so a confirmed push counts as
the source receipt.

## What a refusal does

- Nothing is sent to Graph and the attempt keeps its claim: the task stays
  held.
- `profiled_auto_settlements` has `disposition='held'` and
  `reason='delivery_result_not_deliverable'`; its `evidence` names the cause
  (`evidence->>'cause'`), the process outcome and the number of source
  receipts. A completion an earlier run prepared or possibly sent is held the
  same way and never sent.
- `delivery_decisions` has `decision='held'` and
  `reason='delivery_result_not_deliverable'`, so the result is not announced
  again and the playbook does not retry it.
- `work.complete` answers `refused` with `stale_result` (the host catalog's
  refusal reasons are fixed; the hold carries the real reason).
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
(result 2990e891) and the canaries e43b5172, 56407717 and 5dce1508. A listed
task is not reopened automatically: reopening is an owner or supervisor
decision, made in Graph with the usual task commands.
