# Delivery document: blocked is an answer

Self-repair WS3 (P28). An agent that says it is blocked, or a success that
changed nothing and is not accepted, used to go round a loop: sent back for
policy, the same run again, held, then a timer returned it once more. With
host catalog 2.13.0 the delivery document can tell a result made without some
input from one whose task has nothing new, and a held result is looked at
again by itself when its facts change. The delivery document is the text of the
library playbook `delivery`, so this change does not edit an installed one:
save the Markdown below with `playbook.library.edit` after the server pins
catalog 2.13.0, then compile it with `playbook.library.compile`. It is in force
only when the active run contains it. The shipped
default (`crates/aq-playbook-authoring/defaults/delivery/source.md`) is the
whole document with these changes.

What the host provides (mechanism, no policy):

- `work.read` 2.13.0 facts: `stated_outcome` (`done`, `blocked` or `none`,
  from the last `Outcome:` line of the agent's conclusion), `agent_turns`
  (`-1` when the worker did not count them), `input_revision` (a digest of the
  task's title, description, acceptance criteria, its blockers and their
  states, its workspace grants, owner and supervisor comments and answered
  questions), `attempt_input_revision` (the same digest when the result's
  attempt was offered, `""` when not recorded) and `pending_question`.
- `work.return` 2.13.0 takes the reason `new_input`; `work.hold` 2.13.0 takes
  any reason code (`needs_input` here).
- The server stores the digest of a held result's facts with its hold
  (`delivery_decisions.facts_digest`) and announces `aq.work.result_ready`
  again when its pull request, checks, task input or pending question change,
  at most once per `decision_repeat_ms`. `task.retry` on a held result does
  the same at once. There is no hold timer.
- Every delivery hold notice quotes the agent's conclusion (up to 2048 bytes).

## Sections to delete

- `### Invalid results` and its notification.
- In `## Holding`: "A held result is settled: delivery does not look at it
  again until the supervisor or the owner moves the task on."
- In `## Sending back`: the "Acceptance text" paragraph.

## Rules to change (exact Markdown)

Step 3 of `## Delivery (the parent)` becomes:

````markdown
3. Choose one path from the facts, in this order:
   - A verified review ("Reviews"): complete the task.
   - A result whose agent said it is blocked (facts.stated_outcome is blocked), whatever its outcome: apply "When the agent needs input".
   - A successful result that changed the repository and has a branch and a head: if its head is the head whose checks already failed ("A head whose checks already failed"), hold it. Otherwise publish and land it (step 4).
   - A successful result that changed nothing: judge it as described under "Judging an unchanged result", with or without a head. Met completes the task. Not met applies "When the agent needs input". Never call such a result invalid.
   - A result whose outcome is failed or review_incomplete and whose agent took turns (facts.agent_turns is not 0): when facts.returns is 0, send it back for policy with the resume text under "Sending back". Otherwise apply "When the agent needs input".
   - Anything else: hold it with reason policy and the notification "Delivery is held. The result has no task branch head to deliver."
````

In step 9, "it reports not met and the parent sends the task back for policy,
which holds at the repair cap when its returns are used up" becomes
"it reports not met and the parent applies "When the agent needs input"".

In place of `### Invalid results`:

````markdown
### When the agent needs input

The agent said it is blocked, or its result changed nothing and was not judged met, or it failed again after one resume. Compare facts.input_revision with facts.attempt_input_revision:

- They differ: the task has new input since the attempt started (its text, criteria, dependencies, workspace grants, an owner or supervisor comment, or an answered question). Send it back with the new input text under "Sending back".
- They are equal: hold it with reason needs_input and the needs-input notification under "Holding". Never send it back for a run with the same input: it would end the same way.

### Held results announced again

Delivery announces a held result again when its facts change: its pull request or checks, the task's input, or whether an owner question waits. Decide again from the new facts with the same steps. A held result whose pull request was merged in the meantime goes through publishing and landing, which report merged, and the task completes.
````

In `## Sending back` the kinds gain "new input", the hard-coded cap of
three returns becomes the project Setting `delivery.max_returns` (read as
`project_facts.max_returns`, 0 for no limit), and the cap, policy bullet and
texts become:

````markdown
Given a task, a kind (failed checks, conflict, policy or new input), an optional detail, the returns count from the facts and project_facts.max_returns from the same read, send the task back to its agent or hold it at the repair cap. Report returned, held or superseded.

Except for new input, a return is allowed when max_returns == 0 or returns < max_returns (0 means no limit). When it is not allowed, hold with reason returns_exhausted and the notification "Delivery is held: it used every repair return the project allows (delivery.max_returns). Inspect the latest result and repair history." and report held.

- Policy: reason policy, update_from_main false and the resume text as detail.
- New input: reason new_input, update_from_main false and the new input text as detail. The repair cap does not apply: new input is not a repair.

New input text: The task has new input since your attempt started. Read the task, its comments and answered questions again, and continue from the retained source.
````

In `## Holding` the deleted sentence becomes "A notification is sent once per
result and reason, so a result held again for the same reason sends nothing
new. The server adds the agent's conclusion to every notification.", and the
table gains:

````markdown
| Needs input | `needs_input` | Delivery is held: the agent needs input that the task does not have yet. Answer in the task (a comment, an answered question, a changed description or dependency) and delivery decides again by itself. |
````

## Fixture cases (exact Markdown)

Each case starts from `aq.work.result_ready` for task `task-1` at revision 3
and result `result-1`. Facts not named are those of an ordinary result:
`kind ""`, `changed true`, `branch aq/task-1`, a head, `returns 0`,
`pull_request null`, `failed_checks_head ""`, `agent_turns 12`,
`pending_question false`.

#### Case: blocked with no new input is held once

Facts: `outcome failed`, `stated_outcome blocked`, `input_revision "r1"`,
`attempt_input_revision "r1"`. Expected calls: `work.read`;
`work.hold {reason: needs_input}` answers `held`; `supervisor.notify` with the
needs-input notification answers `sent`. The run ends held. Announced again
with the same facts, the notification answers `duplicate`: one notice.

#### Case: blocked with new input is returned

Facts: `outcome failed`, `stated_outcome blocked`, `input_revision "r2"`,
`attempt_input_revision "r1"`. Expected calls: `work.read`;
`work.return {reason: new_input, update_from_main: false, detail: <new input text>}`
answers `returned`. The run ends returned.

#### Case: an unchanged success judged not met is held, not returned

Facts: `outcome success`, `changed false`, `head ""`, `stated_outcome done`,
`input_revision "r1"`, `attempt_input_revision "r1"`. Expected calls:
`work.read`; `judgment.assess` answers `assessed` with `not_met`;
`work.hold {reason: needs_input}`; `supervisor.notify`. No `work.return`.

#### Case: a failed result with turns is returned once to resume

Facts: `outcome failed`, `stated_outcome done`, `agent_turns 12`,
`returns 0`. Expected calls: `work.read`;
`work.return {reason: policy, update_from_main: false, detail: <resume text>}`.
With `returns 1` and equal input revisions the same result is held
`needs_input` instead.

#### Case: a held result announced again with its pull request merged completes

Facts: `outcome success`, `changed true`, `stated_outcome done`,
`pull_request {state: merged}`. Expected calls: `work.read`; `branch.publish`
answers `published` with the head; `pull_request.await_checks` answers
`passed`; `pull_request.merge` answers `merged`; `work.complete` answers
`completed`. The run ends delivered.

## Where the pieces are tested

- Catalog: aq-playbooks `crates/aq-playbooks-cli/tests/catalog_v2_13_contract.rs`
  and aq-server `aq-playbook-domain` `host10::tests::work_read_2_13_0_*`.
- Facts and input digest: `aq-playbook-domain` `delivery_input::tests`,
  `it_phase` `phase_results::cases::native_outcome_blocked_is_the_stated_outcome`.
- Re-announcement: `it_playbook` delivery tests of `moved_holds`.
