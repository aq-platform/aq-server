# December 23: released results without a delivery decision, and `playbook.inspection.runs` refused for capacity

Task 04507839. The report is from Global message 94cebdad (2026-12-21 ~16:10Z), after deploy 6cad1504 of main 4f24ee98. Settlement on the server worked: the attempts were quiescent and retained. Delivery did not dispatch, though. Those tasks stayed in `result_ready` / `delivery_result_held` with `delivery_decision` null. `playbook.status` reported the reinstall ready. `playbook.inspection.runs` since 1797866000000 came back empty, and paging it was refused with `playbook_capacity_exhausted`. One related result, 8dd41107's fa99b52a, showed `published_without_pull_request`.

These findings come from main 10c96cd0 (which contains 69bfbd7b, PR #1023) and the sandbox's PostgreSQL 17.12. No production data was available.

## Inspection refused for capacity: cause and fix

`playbook.inspection.runs` (`Driver::inspect_runs`) reads through the engine owner thread (`Owner::call(Request::Inspect)`). Before this change, every non-control request went to one FIFO work queue: inspection, runs, binding and installed-artifact reads, catalog reads, admissions, events, fan-outs, cancellations and drives. Production bounds that queue at 8 (`runtime/engine.rs`). A read was therefore refused as `Overloaded` whenever eight pieces of engine work were already queued. It also waited behind every queued item, so it often missed its 2 s owner deadline (`owner_read_error`, also `Overloaded`). Both answers reach the reader as 429 `playbook_capacity_exhausted`. A ranged runs query (`since`) scans up to eight engine pages one after another inside the read gate's 3 s budget. Runs are ordered by id, not by time, so the first page of a range can be empty with a `next_cursor`, and the next page is the one refused. That matches the report: an empty result, then `playbook_capacity_exhausted` on paging.

`driver_gate` (the quantum's capacity, task 38ec75aa) is not involved. Inspection never takes it.

The fix is in `aq-playbook-host`. Read-only requests (`Inspect`, `Runs`, `Binding`, `InstalledArtifact`, the catalog and active artifacts) now wait on their own bounded read queue (`Limits::read_queue`, default 8). The owner thread serves that queue after control and ahead of work. As a result:

- a full work queue never refuses a read;
- a read waits only for the operation already in progress. A drive yields to it after its current transition, as before.

A read can still be refused, retryably, when its own queue or the server's read gate (2 running, 8 waiting) is full, or when one operation in progress keeps the owner thread past the 2 s deadline.

## Released retained results: one delivery run decides

Main with 69bfbd7b already meets the end-to-end requirement on this fixture. The new tests pass on main's delivery code unchanged. A released attempt in production's settled shape (finished, stopped, `retention.kind=retained`, `effects.kind=quiescent`) is named by the server's own `PgDelivery::pending` query. Its `aq.work.result_ready` starts one run, and that run reads the task, publishes once and opens the pull request. In the `published_without_pull_request` case, the next announcement starts exactly one more run. That run reuses the retained publication without a second push and opens the pull request.

No defect was found in dispatch claims, run admission or the `delivery_reconciliation` wake on this path. The deployed main, 4f24ee98 (2026-12-21 15:22Z), does not contain 69bfbd7b (merged as 09fb383e, PR #1023, on 2026-12-22). The production stall is therefore consistent with the deletion pass that 69bfbd7b moves out of the driver gate (see [2026-12-21](2026-12-21-effect-retention-capacity.md)). Confirming it needs the redeploy, which Global owns.

### Not changed: a risk to follow up

Once a run has requested `branch.publish` for a result, `announcement_held` holds a new announcement for as long as the last event's run reads as unfinished. There is no time bound (`bounded` is false once a publication was requested). `playbook_run_finished` reads a run trimmed from the engine's run history (the newest `history_keep`, 10,000) as unfinished. Consider a result whose publishing run was trimmed before the next announcement, for example a `published_without_pull_request` result that waits through heavy run churn. It would wait as `run_unfinished` with no later run. No test here reproduces this, and it was not verified in production. Changing it changes the announcement guard that keeps a second run from publishing. It is left for a separate task.

## Regression coverage

- `aq-playbook-host` `owner::inspection_is_answered_while_the_work_queue_is_full`: the owner thread is held in storage and its one work slot is taken, so the next admission is refused `Overloaded`. An `Inspect` of the runs is still queued and answered. With reads on the work queue (main) it is refused `Overloaded`.
- `owner::bounded_drive_yields_between_transitions_for_queued_inspection` now queues the catalog read while the drive's first commit is in progress (it used to be queued behind the drive). The drive still yields after one transition.
- `it_playbook` `playbook_host9::delivery::commands::read_recovery::published::released::`
  - `a_released_retained_result_is_delivered_by_the_first_run_its_event_starts`
  - `a_released_result_published_without_its_pull_request_gets_it_from_the_next_run`
  - `inspection_runs_is_answered_while_the_engine_work_queue_is_full`: the engine's commit waits on its namespace row and the one work slot is taken, so `Driver::recover` is refused `Overloaded`. `Driver::inspect_runs` still answers with the run.
