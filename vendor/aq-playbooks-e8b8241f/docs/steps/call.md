# call: Start a separate playbook run

A call evaluates input and admits a separate child run from the dependency selected for this run. The child shares no named values with its caller. Waiting calls receive one outcome and output; asynchronous calls return a child handle.
<!-- Sources: crates/aq-playbooks-runner/src/execution/calls.rs: StepExecution::call, child_artifact; crates/aq-playbooks-runner/src/starts.rs: Lineage::child, Invocation::admit, Invocation::into_run; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join -->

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
| `kind` | `call`. |
| `dependency` | Statically named dependency resolved through the run’s frozen dependency manifest. |
| `entry` | Entry point in the called playbook. |
| `input` | Expression supplying the child’s input; the child starts with its own empty named values. |
| `mode` | `wait` pauses for the child; `owned_async` returns an owned handle; `independent` omits owned-child tracking but still draws from the originating root’s budget. |
| `bind` | Name receiving child output in wait mode, or `{ "child": ... }` in other modes. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution/calls.rs: StepExecution::call, child_artifact; crates/aq-playbooks-runner/src/starts.rs: Lineage::child, Invocation::admit, Invocation::into_run; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join -->

## Exits

`wait` follows the child outcome when terminal, using `failed` or `cancelled` when a terminal child has no explicit outcome; missing output becomes null. `owned_async` and `independent` take `started` immediately. Only owned children may be joined.
<!-- Sources: crates/aq-playbooks-runner/src/execution/calls.rs: StepExecution::call, child_artifact; crates/aq-playbooks-runner/src/starts.rs: Lineage::child, Invocation::admit, Invocation::into_run; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join -->

## What it writes

Creates a child run, charges the child budget and records `child_admitted`. Owned modes append to the caller’s children. Wait mode saves a pending child and waiting status; other modes bind a handle. Child completion binds output and follows its outcome.
<!-- Sources: crates/aq-playbooks-runner/src/execution/calls.rs: StepExecution::call, child_artifact; crates/aq-playbooks-runner/src/starts.rs: Lineage::child, Invocation::admit, Invocation::into_run; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

The `land` call passes the task and published head to dependency `land`, entry `main`. It waits, binding the child output as `landing`: `merged` goes to `admit`, `checks_failed` to `may_return`, `held` to `park`, and `failed` or `cancelled` to `failed`.

```json
{
  "op": {
    "kind": "call",
    "dependency": "land",
    "entry": "main",
    "mode": "wait",
    "bind": "landing",
    "input": {
      "op": "object",
      "fields": {
        "task": {
          "op": "ref",
          "root": "input",
          "path": [
            "task"
          ]
        },
        "expected_head_sha": {
          "op": "ref",
          "root": "pub",
          "path": [
            "p",
            "output",
            "head"
          ]
        }
      }
    }
  },
  "edges": {
    "merged": "admit",
    "checks_failed": "may_return",
    "held": "park",
    "failed": "failed",
    "cancelled": "failed"
  },
  "on_error": "failed"
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/deliver-with-callee/draft.json: steps.land; crates/aq-playbooks-runner/src/execution/calls.rs: StepExecution::call, child_artifact; crates/aq-playbooks-runner/src/starts.rs: Lineage::child, Invocation::admit, Invocation::into_run; crates/aq-playbooks-runner/src/pending.rs: Poll::child; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join -->
