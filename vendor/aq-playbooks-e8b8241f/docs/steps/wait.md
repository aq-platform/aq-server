# wait: Wait for an event or a timer

A wait saves a selector and deadline, then pauses the run. With an event contract it selects a matching retained event; without one it is a timer. A received event binds its payload, while a timeout leaves the binding unwritten.
<!-- Sources: crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::wait, check_event_horizon, correlations; crates/aq-playbooks-runner/src/pending.rs: Poll::event, winning_event, event_matches -->

## Saved run model

A run is one saved record: its current step, named values, and at most one
pending operation. The engine saves it after every step transition. `bind` adds
a named value for later expressions. Join members are values holding handles
of operations or owned children started in flight. An answer stays recorded:
chained joins on the same member answer immediately once it has answered,
allowing a playbook to branch on a late answer. A called playbook is a separate
run sharing no named values with its caller: input goes in; one outcome and
an output come back. Answers remain available while the run cohort is live.
<!-- Sources: crates/aq-playbooks-runner/src/execution/advance.rs: advance; crates/aq-playbooks-runner/src/commits.rs: Engine::transaction_report_at; crates/aq-playbooks-runner/src/starts.rs: Invocation::into_run; crates/aq-playbooks-runner/src/pending.rs: Poll::completed, Poll::child, Join::completed, Participant::find; crates/aq-playbooks-runner/src/retention/cohorts.rs: cohort_settled, remove_cohorts -->

## Fields

All steps have `op` (the operation with its `kind` tag), `edges` (outcome-to-step targets), and `on_error` (error continuation). Ordinary step errors roll back the attempted transition before routing; absent a target, the run blocks. Inside a loop the loop failure policy controls routing; exhausted budgets fail the run. Return forbids transitions.
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Step, Operation; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_name_and_edges, validate_operation; crates/aq-playbooks-runner/src/execution/advance.rs: advance, route_error -->

| Field in `op` | Meaning |
| --- | --- |
| `kind` | `wait`. |
| `event` | Null for a timer, otherwise a contract reference with `name` and `fingerprint`. |
| `correlation` | Exact event correlation fields mapped to expressions yielding strings; empty for a timer. |
| `minimum_revision` | Optional expression yielding a nonnegative integer; requires an event with revisions. |
| `deadline_ms` | Positive relative duration bounded by the run duration and, for events, retention horizon. |
| `bind` | Name receiving the received event payload; no write on timeout. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::wait, check_event_horizon, correlations; crates/aq-playbooks-runner/src/pending.rs: Poll::event, winning_event, event_matches -->

## Exits

`received` takes the earliest accepted matching event by sequence, with equal contract, scope string and correlation, revision at least the minimum, and acceptance no later than the deadline. This includes already retained events. If none matches and the deadline has elapsed, `timeout` fires. A timer has only `timeout`.
<!-- Sources: crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::wait, check_event_horizon, correlations; crates/aq-playbooks-runner/src/pending.rs: Poll::event, winning_event, event_matches -->

## What it writes

Saves a wait record and pending event, sets waiting status, and polls immediately. Receipt of an event records its winner and writes `bind`; timeout marks the record expired. The selected edge updates the current step and clears pending.
<!-- Sources: crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::wait, check_event_horizon, correlations; crates/aq-playbooks-runner/src/pending.rs: Poll::event, winning_event, event_matches; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

The timer waits 600000 milliseconds, writes no `waited` value, then takes `timeout` to `read`. This rereads the task after ten minutes instead of relying on the original description.

```json
{
  "op": {
    "kind": "wait",
    "event": null,
    "correlation": {},
    "minimum_revision": null,
    "deadline_ms": 600000,
    "bind": "waited"
  },
  "edges": {
    "timeout": "read"
  },
  "on_error": "failed"
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/notify-when-ready/draft.json: steps.wait; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::wait, check_event_horizon, correlations; crates/aq-playbooks-runner/src/pending.rs: Poll::event, winning_event, event_matches -->
