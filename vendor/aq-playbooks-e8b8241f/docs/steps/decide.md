# decide: Choose an edge from a predicate

A decide evaluates a predicate against the run’s current values. Boolean true and false take their respective edges; a missing or unknown value takes `unknown`. It creates no operation and binds no value.
<!-- Sources: crates/aq-playbooks-runner/src/execution.rs: StepExecution::decide; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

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
| `kind` | `decide`. |
| `predicate` | Expression expected to evaluate to a boolean, missing value, or unknown value. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution.rs: StepExecution::decide; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Exits

`true` and `false` select the matching boolean result. `unknown` handles missing or unknown evaluation. A known nonboolean value or evaluation failure is an error, not an `unknown` result.
<!-- Sources: crates/aq-playbooks-runner/src/execution.rs: StepExecution::decide; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## What it writes

Updates the current step and writes a branch receipt. It does not add a named value or pending operation.
<!-- Sources: crates/aq-playbooks-runner/src/execution.rs: StepExecution::decide; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

The `check` step compares `task.facts.description` with the empty string. Empty goes to `remind`; nonempty goes to `described`; missing or unknown goes to `failed`.

```json
{
  "op": {
    "kind": "decide",
    "predicate": {
      "op": "eq",
      "left": {
        "op": "ref",
        "root": "task",
        "path": [
          "facts",
          "description"
        ]
      },
      "right": {
        "op": "literal",
        "value": ""
      }
    }
  },
  "edges": {
    "true": "remind",
    "false": "described",
    "unknown": "failed"
  },
  "on_error": null
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/notify-when-ready/draft.json: steps.check; crates/aq-playbooks-runner/src/execution.rs: StepExecution::decide; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->
