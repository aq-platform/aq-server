# return: Finish with one outcome and output

A return evaluates an output and checks it against the current entry’s declared outcome schema. It completes the run with that outcome and output once its owned children and operations have settled. If owned work remains, it saves the intended return and enters finishing status.
<!-- Sources: crates/aq-playbooks-runner/src/execution.rs: StepExecution::return_outcome, settle_finishing; crates/aq-playbooks-runner/src/run_transitions.rs: settled, RunTransition::finish; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation -->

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
| `kind` | `return`. |
| `outcome` | Declared outcome name of this run’s entry point. |
| `output` | Expression evaluated to the output, checked against the outcome schema and payload byte limits. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution.rs: StepExecution::return_outcome, settle_finishing; crates/aq-playbooks-runner/src/run_transitions.rs: settled, RunTransition::finish; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation -->

## Exits

There are no outgoing edges: `edges` must be empty and `on_error` null. Successful return is terminal, or waits in finishing status until owned work settles. Invalid output is an error; with no error continuation it blocks (budget exhaustion fails the run).
<!-- Sources: crates/aq-playbooks-runner/src/execution.rs: StepExecution::return_outcome, settle_finishing; crates/aq-playbooks-runner/src/run_transitions.rs: settled, RunTransition::finish; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation -->

## What it writes

If settled, writes completed status, outcome, output, terminal sequence and a terminal receipt, clearing pending. Otherwise saves pending_return and finishing status with a finishing receipt; settlement later records the terminal result. A waiting caller receives this outcome and output in its own binding.
<!-- Sources: crates/aq-playbooks-runner/src/execution.rs: StepExecution::return_outcome, settle_finishing; crates/aq-playbooks-runner/src/run_transitions.rs: settled, RunTransition::finish; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

After `message.send` returns `queued`, `reminded` returns outcome `reminded` with null output. It binds no new value; a waiting caller can receive that null as its call output.

```json
{
  "op": {
    "kind": "return",
    "outcome": "reminded",
    "output": {
      "op": "literal",
      "value": null
    }
  },
  "edges": {},
  "on_error": null
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/notify-when-ready/draft.json: steps.reminded; crates/aq-playbooks-runner/src/execution.rs: StepExecution::return_outcome, settle_finishing; crates/aq-playbooks-runner/src/run_transitions.rs: settled, RunTransition::finish; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation -->
