# Stopped attempts without a result settle after the worker frees the slot (2026-12-20)

Task `2667f485`. This regressed after the fixes for owner `task.retry`
starvation (`2fc2d07f`) and `slot_not_reported_held` (`5d1e2f30`).

## Case

On 2026-12-19 and 2026-12-20 six attempts on three nodes stopped without a
result. Five never reported. Three of those ran 1-2 s each and failed service
provisioning: "required PostgreSQL service was unavailable". Each showed
`effects=unknown`, `retention=pending` and replacement blockers
`[effects_unknown, source_not_retained]`. Recovery said
`reconcile_worker_effects` and named `aq_worker` as its owner. The worker had
already freed the slot, so `worker.hold_diagnosis.request` could only return
`unavailable` / `slot_not_reported_held`. The only way out was
`attempt.abandon`. That lost the unretained work, and an approved `task.retry`
waited indefinitely.

## Cause

Only result-driven owners set effects to `quiescent` and retention to
`retained`: automatic settlement, rework facts, launch-failure facts and
source-unavailable expiry. A lost-attempt release and a launch closure also set
them. None of these runs for an attempt that has a verified Stopped receipt but
no result report. Nothing in the server settled such an attempt, and the worker
had nothing left to reconcile once it freed the slot.

## Change

`profiled_execution::stopped_settlement` settles a held, stopped attempt with
no result. The housekeeping loop runs it every 15 s, next to the launch-closure
sweep. It acts once one of these holds:

- a fresh slot report of the node's current boot no longer lists the slot;
- the worker's boot changed;
- the result is `REPORT_OVERDUE_MS` (30 min) overdue;
- at once, for a launch that the worker's Started or closure evidence shows was
  refused with `required_service_unavailable` and that made no AQ-mediated
  effect.

It writes:

- **Effects**, which always reach a terminal disposition:
  - `reconciled` (`aq.stopped-effects/…`): every Graph operation of the
    attempt is final.
  - `unrecoverable` (`aq.effects-unrecoverable/…`): the receipt names the
    operations whose outcome is unknown or inconsistent. A successor never
    re-dispatches them.
  - `launch_refused` (`aq.launch-refused-effects/…`).

  An operation that is still queued or dispatching is read again on the next
  pass.
- **Source**, taken from the first of these that is available:
  - the newest server-confirmed checkpoint the worker retained
    (`checkpoint_retained`);
  - for a Git-granted attempt, its task branch. A moved branch gives
    `task_branch_pushed`. An unmoved branch gives
    `unpushed_work_not_retained`: the owed push is given up.
  - the attempt's own verified input export (`input_export`).

  When none is available it records `source_unavailable` with the reason.

Each outcome and its evidence goes into `stopped_attempt_settlements`, a new
migration. `attempt.show` returns it as `stopped_settlement`.
`worker.hold_diagnosis.request` on a freed slot still answers
`slot_not_reported_held`, and now also returns `attempt_evidence`: the newest
verified journal diagnosis, the stop, the settlement and a `next_action`.

A launch closure whose service evidence names `required_service_unavailable`
now proves nonstart, as a suppression does. Its settlement still refuses any
execution history or effect, so it settles as a closed launch: `not_started`,
source retained, effects quiescent.

The owner never releases the claim. B4 re-assesses under its locks, so
`task.retry` and ordinary scheduling replace the attempt without abandoning it.

## Not covered here

The worker pushing a checkpoint to the aq-git task branch before it frees the
slot is aq-worker behaviour. That is a separate repository, vendored here as a
pinned archive. This server reads such a checkpoint, either as a confirmed
import or as a moved task branch. Without one, it records why no checkpoint was
retained.

## Stopped attempts with a result (task 7d3c1e52)

Recovery `reconcile_worker_effects` named `aq_worker` as its owner, and the
`replacement_effects_unreconciled` hold waited for a worker effects receipt.
No aq-worker revision sends one: the only legacy path,
`receipt_recovery_v1` posting to `/v1/worker/profiled-v2/receipt-inventory`,
was removed (aq-worker #337 and P56 here), because the server reads custody
from aq-git. Stopped attempts with a result stayed held for good. The
result-driven owners record effects and source only for reworked, delivered,
launch-failed and retried results.

`stopped_settlement` now also settles a held, stopped attempt whose current
result has empty `pending_effect_ids`. It uses the same triggers (slot freed or
report overdue) and the same effects disposition from the attempt's operation
ledger. It leaves the attempt to its other owners when an owner disposition is
recorded, a task completion is recorded, or the result's settlement is
`confirmed`, `prepared` or `possible`. The row's evidence names the result
(`evidence.result`).

Source custody adds three outcomes to the ones above:

- `result_pushed`: the task branch head the result named, which aq-git
  confirmed when the result was recorded.
- `merged_to_main`: delivery recorded the result head as merged into main.
  This uses the merge evidence or ancestry receipt for the result, a merge of
  the branch head, or a merged pull request at that head. The task branch may
  be unmoved or deleted. A result whose PR merged after delivery renumbered a
  migration on top of it counts too, because the merge evidence names the
  result.
- `open_pull_request`: the branch head is the head of the task's open pull
  request.

A task branch that is missing in aq-git (it had a lease) and has no such
publication is `task_branch_missing`. Its evidence names `owner: aq_server`.
Retention stays pending and the next pass reads aq-git again. Before this
change a missing branch counted as a moved branch. A result that reported
changes without a Git grant or retained checkpoint is `source_unavailable`
(`result_source_not_retained`). A result that changed nothing on an unmoved
branch is `result_unchanged`. When the server settles a result's source, it
ends any `source_push_owed` hold of the task: the stopped worker will not push.

Recovery advice now names the server: `replacement_effects_unreconciled` and
`failed_checkpoint_effects_outstanding` (no delivery pending) are
`aq_server` / `settle_stopped_effects`. `replacement_source_retention_unknown`
is `aq_server` / `verify_retained_source`. The recovery pass rewrites existing
`aq_worker` / `reconcile_worker_effects` rows at their next check. The
housekeeping sweep settles the attempts on its next pass after deploy.

`/v1/worker/profiled-v2/receipt-inventory` answers any method with
`410 Gone` and `{"error":"route_retired"}`. It reads neither body nor
credential and logs only at debug level. It replaces an unmatched-route 404
and its "API request refused" warning.

## Stopped attempts that the sweep never reached (task 0643291e)

### Case

On 2026-12-21 attempts `9d17fab3` and `18149c9e` finished on worker
`ce69353e` at about 14:29Z. Each had a native stop receipt, and the worker
had handed off (`worker.hold_diagnosis`: slot not held). At 15:51Z, after
their execution deadline (15:47:59Z) had passed, `attempt.show` still had
effects `unknown`, retention `pending`, blockers
`[effects_unknown, source_not_retained]`, and no settlement of any kind (no
auto settlement, no settlement evaluation). That morning PostgreSQL had
crashed, and `platform.diagnostics` showed slow statements, among them
`DELETE FROM playbook_effects`. Recovery advice still named
`reconcile_worker_effects`. Current code no longer writes that action, so
those recovery rows were written by an older server build (see "Not
verified" below).

### Cause

`stopped_settlement` never wrote a row for these attempts. A stopped attempt
is settled only by the housekeeping sweep, and the sweep could fail on every
pass without leaving a trace:

- It was one step of the serial housekeeping loop, run every 15 ticks after
  about ten other steps. One `run_sweep` budget of 4 s covered the whole page
  of up to 8 attempts.
- For every candidate whose retention was not retained, `settle` read the
  task branch from aq-git (a remote `ref.show`) **before** it checked under
  its locks whether the attempt was due. Attempts that were not due yet, or
  that another owner keeps, cost a remote read on every pass.
- When the budget ran out, the page was dropped as `Incomplete` and nothing
  was logged. A refused settlement was logged only at debug level. Under a
  slow database (lock timeouts, slow statements) or a slow aq-git, the first
  attempt of a page alone can use the whole budget, so the page timed out on
  every pass and no `stopped_attempt_settlements` row was ever written.
- Due-ness also had a gap. Without a fresh slot report of the node's current
  boot, and without a stop time older than `REPORT_OVERDUE_MS`, the attempt
  was `slot_still_held`. An expired execution deadline did not count, even
  though no grant then lets the worker run, push or report.

### Change

- `stopped_settlement::settle` decides due-ness under its locks first. It
  reads aq-git only for a due attempt and then runs the pass again with the
  branch. A not-due attempt costs no remote I/O.
- A new trigger, `execution_deadline_expired`: once the attempt's execution
  deadline (`execution_deadline_ms` in its hot state) has passed, the attempt
  is due whatever its slot report says. It is checked after the slot and the
  `report_overdue` triggers. The settlement row, and its effects and source
  dispositions, are then recorded as for the other triggers. Retention is
  retained, or the row names the explicit reason it is not (for example
  `source_unavailable` or `task_branch_missing`). Migration
  `stopped_settlement_deadline` adds the value to the row's `trigger` check.
- The sweep runs on its own 15 s loop next to the checkpoint and offer-wait
  loops. It no longer waits behind the other housekeeping steps. Each
  attempt has its own 8 s bound (`SETTLE_TIMEOUT`), so one slow attempt
  never holds up the rest of the page. A refused or timed-out settlement and
  a failed page are logged at warn level.

Regression test:
`native_offers::node_slots::stopped_settlement::an_expired_execution_deadline_settles_a_handed_off_stopped_attempt`.

### Not verified

The production rows of the two attempts could not be read from the task
sandbox. Which of the failure modes above stopped them, and whether the
server build running at 14:29Z already contained `stopped_settlement` for
results (task 7d3c1e52), was not confirmed. The `reconcile_worker_effects`
recovery rows suggest an older build. After deploy, check `attempt.show`
for `stopped_settlement` on both attempts, and check the server log for
`stopped attempt settlement deferred` warnings.

## Cancelled attempts on a rebooted node (task fce6744f)

### Case

On 2026-12-24 attempt `e571b9dc` was cancelled after its node rebooted from
boot `6d4f4337` to boot `d28219d5`. The global supervisor released slot 2 with
`worker.slot.release`. The attempt still showed `cancelling`, stop `running`,
effects `unknown` and retention `pending`. `attempt.abandon` was refused
because there was no verified stop proof, and the task's recovery repeated
`verify_stop` for more than three hours. The old boot can never report again,
so nothing could prove the stop.

### Change

A process cannot outlive its machine's reboot.
`profiled_execution::reboot_stop` proves the stop on the server when all of
these hold:

- the node's fresh slot report comes from a boot other than the attempt's
  boot, and from a machine boot other than the guardian's;
- that report does not hold the attempt's slot, and the newer boot has not
  re-adopted the attempt's host;
- the slot was released, either by a completed `worker.slot.release` bound to
  the node's current boot or by the worker's verified held-slot stop
  diagnosis from a newer boot.

The proof is recorded as a lost-attempt release with proof kind
`reboot_slot_release` (migration 0356), reason `lost_after_reboot`, not
charged. Its proof names the old boot, the new boot and the release. The hot
stop then cites `aq.lost-attempt-release/<attempt>`, which the existing stop,
compute and incarnation guards already accept. The stopped-attempt settlement
sweep runs this proof first, then settles effects and source from what AQ holds
(trigger `slot_freed`, `worker_boot_changed`). After that, B4 replaces the
attempt from its retained source, or `attempt.abandon` is accepted.
`attempt.abandon` also tries the proof itself before it checks for a stop.
Migration 0356 also extends the abandonment guard trigger
(`profiled_stopped_disposition_guard`, 0133) so that it accepts a hot stop
citing a lost-attempt release with the same receipt digest. Without that
change the guard refused the insert and abandonment failed with a storage
conflict.

When the proof is incomplete,
`aq_machine_control::lost::reboot::evidence` names the missing evidence, who
supplies it and the command:

| Missing | Owner | Command |
| --- | --- | --- |
| `fresh_slot_report_missing` | node operator | `worker.list` |
| `newer_boot_missing` / `machine_not_rebooted` / `host_readopted` | `aq_worker` | `worker.hold_diagnosis.request` |
| `slot_reported_held` | global supervisor | `worker.slot.release` |
| `slot_release_missing` | `aq_worker` | `worker.hold_diagnosis.request` |
| `slot_reassigned` / `attempt_slot_unknown` | AQ operator | `attempt.show` |

`attempt.show` returns this as `stop_evidence` for a cancelled or expired
attempt. `task.work` recovery shows it in place of `verify_stop` and changes
the action to `supply_stop_evidence` or `record_reboot_stop`. The refusal from
`attempt.abandon` includes it too.
