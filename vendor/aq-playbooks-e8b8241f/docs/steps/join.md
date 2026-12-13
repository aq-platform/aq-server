# join: Observe answers from operations or children

A join evaluates member handles belonging to this run and waits for answers according to its mode and deadline. Answers are retained, so a later join on the same member can answer immediately with another outcome filter. Joining does not consume an answer.
<!-- Sources: crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join; crates/aq-playbooks-runner/src/pending.rs: Poll::join, Join::completed, Join::qualifies, Join::outcome, Join::output, Join::entry, Join::finish, Participant::find -->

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
| `kind` | `join`. |
| `members` | Expressions yielding owned child handles (`child` or a child id string) or owned operation handles (`handle`). Duplicates are refused. |
| `member_keys` | Optional stable output keys, one unique valid name per member; empty uses participant ids. |
| `mode` | `all` waits for all; `any_completion` selects the first completion; `any_accepted` selects the first qualifying completion. |
| `accepted_outcomes` | Outcome filter for successful participants; empty accepts any successful outcome in `all`. Required for `any_accepted`; forbidden for `any_completion`. |
| `deadline_ms` | Positive relative duration, bounded by the run duration. |
| `remaining` | `track` leaves unfinished members running; `cancel` requests cancellation of unfinished members when the join exits. |
| `bind` | Name receiving the selected answers as an object keyed by member key or participant id. |
<!-- Sources: crates/aq-playbooks-model/src/lib.rs: Operation, RetryPolicy; crates/aq-playbooks-model/src/structure/steps.rs: StepCheck::validate_operation, invoke, wait, wait_for_event, for_each, call, join_types, join_qualifier, join_limits; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join; crates/aq-playbooks-runner/src/pending.rs: Poll::join, Join::completed, Join::qualifies, Join::outcome, Join::output, Join::entry, Join::finish, Participant::find -->

## Exits

`all` takes `completed` if every member qualifies, otherwise `no_match` once all finish. `any_completion` takes `completed` for the first completion regardless of outcome. `any_accepted` takes `completed` on the first successful matching outcome, or `no_match` when all finish without one. Otherwise `timeout` fires at the deadline. Eligible completions accepted by the deadline are considered before timeout, ordered by receipt sequence.
<!-- Sources: crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join; crates/aq-playbooks-runner/src/pending.rs: Poll::join, Join::completed, Join::qualifies, Join::outcome, Join::output, Join::entry, Join::finish, Participant::find -->

## What it writes

Saves pending join parameters and waiting status, then polls immediately. On exit writes an answer object: each entry contains `outcome` and `output`, plus `participant` when member_keys are supplied. All mode includes all eligible answers; any modes include at most one selected answer (possibly none on timeout/no_match). It applies remaining policy, follows the edge, and clears pending.
<!-- Sources: crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join; crates/aq-playbooks-runner/src/pending.rs: Poll::join, Join::completed, Join::qualifies, Join::outcome, Join::output, Join::entry, Join::finish, Participant::find; crates/aq-playbooks-runner/src/run_transitions.rs: RunTransition::follow -->

## Worked example

`await_build` joins `build_op`, accepting `built`. On `no_match`, `await_failure` joins that same handle accepting `failed`; the recorded answer is available immediately. This branches on an answer that arrived after invocation without starting a second operation. The output is under key `b` (or `f` in the second join).

```json
{
  "op": {
    "kind": "join",
    "members": [
      {
        "op": "ref",
        "root": "build_op",
        "path": []
      }
    ],
    "member_keys": [
      "b"
    ],
    "mode": "all",
    "accepted_outcomes": [
      "built"
    ],
    "deadline_ms": 1860000,
    "remaining": "track",
    "bind": "build"
  },
  "edges": {
    "completed": "land",
    "no_match": "await_failure",
    "timeout": "park"
  },
  "on_error": "failed"
}
```
<!-- Sources: crates/aq-playbooks-compiler/authoring-examples/deliver-with-callee/draft.json: steps.await_build; crates/aq-playbooks-runner/src/execution/waits.rs: StepExecution::join; crates/aq-playbooks-runner/src/pending.rs: Poll::join, Join::completed, Join::qualifies, Join::outcome, Join::output, Join::entry, Join::finish, Participant::find -->
