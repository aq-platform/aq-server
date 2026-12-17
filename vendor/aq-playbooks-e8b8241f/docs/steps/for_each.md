# for_each: Visit a bounded collection serially

A for_each evaluates an array once and visits its body for each item, using a saved loop frame. The body must route back to the for_each step to advance. This runner supports concurrency 1. After the final item, or an empty array, execution continues at `next`.
<!-- Sources: crates/aq-playbooks-runner/src/execution/iteration.rs: StepExecution::for_each, start_loop, advance_loop, reserve_iteration; crates/aq-playbooks-runner/src/execution/advance.rs: advance, route_error -->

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
| `kind` | `for_each`. |
| `collection` | Expression evaluated once to an array on entry. |
| `item` | Temporary named value for the current element; the previous value is restored on loop exit. |
| `body` | First body step for each element; body continuations return to this loop’s step id. |
| `next` | Continuation after an empty collection or the final iteration. |
| `max_items` | Finite maximum collection size; exceeding it is an error. |
| `concurrency` | Must be 1; parallel foreach is unsupported. |
| `on_failure` | `continue` routes body errors back to the loop for the next item; `stop` unwinds this frame and uses the loop step’s on_error. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution/iteration.rs: StepExecution::for_each, start_loop, advance_loop, reserve_iteration; crates/aq-playbooks-runner/src/execution/advance.rs: advance, route_error -->

## Exits

This operation uses `body` and `next` directly, rather than named edges. Body errors follow `on_failure`; without a usable error target the run blocks. Exhausted budgets fail the run rather than taking the ordinary error route.
<!-- Sources: crates/aq-playbooks-runner/src/execution/iteration.rs: StepExecution::for_each, start_loop, advance_loop, reserve_iteration; crates/aq-playbooks-runner/src/execution/advance.rs: advance, route_error -->

## What it writes

Saves a loop frame containing the evaluated collection and index, writes the current `item`, charges iteration budget and records an `iteration` receipt. Returning to the loop advances the index. At normal exit it pops the frame and restores or removes `item`; other named values written by body steps remain.
<!-- Sources: crates/aq-playbooks-runner/src/execution/iteration.rs: StepExecution::for_each, start_loop, advance_loop, reserve_iteration; crates/aq-playbooks-runner/src/execution/advance.rs: advance, route_error; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

Adaptation of `notify-when-ready`: wrap its `wait` timer in a one-item loop. Use body `wait`, next `read`, and change the timer’s timeout target to `each`. The timer runs once, returns to `each`, and the loop restores `n` before entering `read`. This is an adaptation, not an existing step in that draft.

```json
{
  "op": {
    "kind": "for_each",
    "collection": {
      "op": "literal",
      "value": [
        1
      ]
    },
    "item": "n",
    "body": "wait",
    "next": "read",
    "max_items": 1,
    "concurrency": 1,
    "on_failure": "stop"
  },
  "edges": {},
  "on_error": "failed"
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/notify-when-ready/draft.json: steps.wait; crates/aq-playbooks-runner/src/execution/iteration.rs: StepExecution::for_each, start_loop, advance_loop, reserve_iteration; crates/aq-playbooks-runner/src/execution/advance.rs: advance, route_error -->
