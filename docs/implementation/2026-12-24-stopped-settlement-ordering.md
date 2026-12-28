# Stopped-attempt effects before slot release, and settlement record times (2026-12-24)

Task d1f7587e, split from AQ Worker task 84a0156f criterion 3.

## Case

Attempt f3a5f4d9 (node 54cc300b, slot 4, result 716f0d2c, server head
f6820f19). Its `stopped_settlement` row had `recorded_at_ms` 02:30:04.659Z and
trigger `slot_freed`. The `slot_reported_free` report it cited was observed at
02:30:30.600Z, and effects became quiescent at 02:30:34.681Z. Effects were
recorded only after the slot release, and the row's time was earlier than the
evidence it cited.

## Cause

- Effects. The stopped-settlement sweep reconciled the ledger at
  `stop_recorded` only for an attempt **without** a result. Once a result was
  reported, a pass with the slot still held returned
  `NotDue("slot_still_held")` and left effects `unknown` until the slot
  release (or the overdue or deadline boundary). Also, nothing reconciled
  effects between the Stopped acknowledgement and the next 15 s sweep. A worker
  that frees its slot within that window always released before effects were
  known.
- Record time. `record_locked` kept the first insert's `recorded_at_ms` when a
  later pass changed the trigger. A `stop_recorded` row that was written
  before the slot release became `slot_freed` with the old time and the new
  slot evidence.

## Change

- `stopped::report_stop` (the `/v1/worker/profiled/stopped` route) records
  the stop and then runs `stopped_settlement::settle_at_stop` before it
  answers. That pass is bounded to 2 s and reads no aq-git. The worker frees
  the slot only after this acknowledgement, so effects that are known at the
  stop (every Graph operation final, or none at all) are recorded before the
  slot release.
- The sweep's `stop_recorded` pass now also reconciles effects for a stopped
  attempt whose result names no pending effect. Source custody still waits for
  the existing freed-slot, report-overdue or deadline boundary.
- `recorded_at_ms` is now the time the row's **current** trigger was
  recorded. A new trigger rewrites it. While the trigger is unchanged, the
  evidence that trigger cites (`slot`, `trigger_at_ms`) is kept from the pass
  that recorded it. The evidence has a new key, `trigger_at_ms`, which is the
  server time of the cited fact: the stop receipt, the slot report's
  **receive** time (`slot.report_received_at_ms`; `report_observed_at_ms` is
  the worker's clock), stop plus `REPORT_OVERDUE_MS`, the execution deadline,
  or the service-provisioning record. It is never later than `recorded_at_ms`.

## Contract limits

Effects are recorded *before* the slot release only when they are known at the
stop. The sweep records them later, possibly after the slot release, in these
cases:

- a Graph operation is still queued or dispatching at the stop
  (`effects_disposition = in_flight`);
- the at-stop pass is refused or times out (logged at warn level as
  `stopped attempt effects deferred to the sweep`; the stop itself stays
  recorded and acknowledged).

In those cases the row says so: it shows `in_flight` or no row, and then
`reconciled` or `unrecoverable` with its own trigger time.

## Regression tests

- `native_offers::node_slots::stopped_settlement::effects_known_at_the_stop_are_recorded_before_the_slot_is_released`
- `native_offers::node_slots::stopped_settlement::a_slot_freed_settlement_is_never_recorded_before_the_report_it_cites`
- `profiled_results::pushed_ref::stopped_result::a_stopped_result_with_a_moved_task_branch_is_settled_without_a_worker_receipt`
  (result reported before the slot release: effects are recorded at once)
