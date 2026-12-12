# invoke: Invoke a registered command

An invoke evaluates its input, validates the pinned command contract, and saves an intent for dispatch. It waits for a result, or follows `accepted` with an operation handle when that edge is declared. `bind` names the output or handle for later steps.
<!-- Sources: crates/aq-playbooks-runner/src/execution/effects.rs: StepExecution::invoke, StepExecution::command; crates/aq-playbooks-runner/src/pending.rs: Poll::effect, Poll::completed, Poll::accepted, schedule_retry -->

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
| `kind` | `invoke`. |
| `command` | Contract reference: `name` and exact `fingerprint` of the registered command. |
| `input` | Expression evaluated against this run’s context; must satisfy the command input schema. |
| `bind` | Name receiving the command output, or `{ "handle": ... }` on asynchronous admission. |
| `retry` | Null or a bounded business retry policy: `max_attempts` includes the first attempt, `backoff_ms` is the delay, `outcomes` selects results to retry. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution/effects.rs: StepExecution::invoke, StepExecution::command; crates/aq-playbooks-runner/src/pending.rs: Poll::effect, Poll::completed, Poll::accepted, schedule_retry -->

## Exits

Every declared command outcome follows the same-named edge. `accepted` follows asynchronous admission when that edge exists; otherwise the invoke keeps waiting for completion. A retryable outcome schedules another attempt until `max_attempts`, then binds the output and follows that outcome. Rejected admission routes an error; an unknown effect blocks the run.
<!-- Sources: crates/aq-playbooks-runner/src/execution/effects.rs: StepExecution::invoke, StepExecution::command; crates/aq-playbooks-runner/src/pending.rs: Poll::effect, Poll::completed, Poll::accepted, schedule_retry -->

## What it writes

Saves an intent, its input digest and deadline, a pending effect, waiting status, and an `intent` receipt. Completion writes `bind`; retries update attempts and the pending retry deadline with a `business_retry` receipt. Following an edge records a branch and clears pending.
<!-- Sources: crates/aq-playbooks-runner/src/execution/effects.rs: StepExecution::invoke, StepExecution::command; crates/aq-playbooks-runner/src/pending.rs: Poll::effect, Poll::completed, Poll::accepted, schedule_retry; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

The `read` step calls `work.read` with the input task as subject. An `observed` answer becomes `task` and goes to `check`; `refused` goes to `unreadable`. In the draft the command name is shorthand; compilation supplies its fingerprint.
<!-- Sources: crates/aq-playbooks-compiler/src/draft/fill.rs: resolve_steps, reference -->

```json
{
  "op": {
    "kind": "invoke",
    "command": "work.read",
    "bind": "task",
    "retry": null,
    "input": {
      "op": "object",
      "fields": {
        "subject": {
          "op": "ref",
          "root": "input",
          "path": [
            "task"
          ]
        }
      }
    }
  },
  "edges": {
    "observed": "check",
    "refused": "unreadable"
  },
  "on_error": "failed"
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/notify-when-ready/draft.json: steps.read; crates/aq-playbooks-runner/src/execution/effects.rs: StepExecution::invoke, StepExecution::command; crates/aq-playbooks-runner/src/pending.rs: Poll::effect, Poll::completed, Poll::accepted, schedule_retry -->
