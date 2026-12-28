# The `checks` playbook: an agent runs its project's checks

Self-repair WS4 (P34, P35, P36). A task's agent can run the project's
required checks on its branch before it hands in, instead of finding out from
delivery after a return. The server ships the playbook as the server-scoped
source `checks` (binding `aq.checks`, `crates/aq-playbook-authoring/defaults/checks/`),
installed on a new installation with the other defaults and, once, on an
existing one that never had a source with that id.

## Starting it

From the task sandbox:

```sh
aq playbook run start --param playbook_id=checks --param 'input:={"task":"<task id>"}'
aq playbook run wait --param run_id=<run_id> --param timeout_ms=600000
```

`input:=` passes the input as a JSON object. With `input=`, the CLI sends a
JSON string, and the start is refused with 400 `The input does not match this
playbook entry`. A retained integration attempt's `retained-integration-ci` check
is not recorded by this playbook: see
[the integration attempt's own receipt](../operations/retained-local-integration.md#the-integration-attempt-records-its-own-ci).

Repeat the wait while it answers `"status":"running"`. The server serves at
most 10 s per wait request; the `aq` CLI repeats capped waits up to the whole
`timeout_ms`, so one command can still wait ten minutes. The run's `outcome` is
one of:

| Outcome | Meaning |
| --- | --- |
| `passed` | Every required check passed on the published head. |
| `checks_failed` | `output.names`: the failed checks; `output.log`: the excerpt of their logs (each check's name and page, then failing tests, panics, compiler or error lines, else the failed step's last lines). |
| `conflict` | The branch does not merge with the default branch. Merge `main` and run again. |
| `closed` | The pull request was closed. |
| `pending` | The checks did not finish within the Setting `global.delivery_limits` `longest_check_wait_ms` (default one hour), or an operation is still pending. Run again: a second wait on the same head is not a new check run. |
| `refused` | The branch could not be published or the pull request opened. The answer's `cause` names the refused command, its `code`, `detail` and `required_action` (for example `check_run_retained_result` and the result to settle; see below). |
| `limit` | The task started `project.<id>.delivery.max_check_runs` check runs already (0 is no limit). |
| `unconfigured` | `project.<id>.delivery.required_checks` is unset. |
| `no_checks` | The project requires no checks. |
| `failed` | The playbook itself failed. The answer's `cause` names the last command the run could not complete: its `step`, `command`, engine `status`, and the typed `class`, `code` and `required_action` (for example `timeout` / `deadline_expired_in_engine` for a `work.read` whose deadline passed before the engine dispatched it). `cause` is null when no command failed. |

## What the host does for it (catalog 2.14.0)

A delivery command from a playbook run started by a task
(`playbook_admissions.started_by_task`) may name only that task, which needs
no result:

- `branch.publish` publishes the head the task branch has in central aq-git
  now over the forge branch as it is (no result head, no refresh, no retained
  publication).
- `pull_request.open` opens a **draft** pull request, or finds the task's
  open one; a pull request a finished result left is never reused. The draft
  is recorded (`delivery_pull_requests.checks_draft`); delivery marks it ready
  for review before it publishes a result, so it is never taken for an
  owner's draft hold.
- `pull_request.await_checks` waits for the checks of the pull request head
  as it is; a head behind the base is not a reason to wait or refresh. An
  accepted wait counts one check run (`delivery_pull_requests.check_runs`)
  when the published head differs from the head of the last counted run
  (`check_runs_head`), so a wait that timed out can be repeated on its head.
  A wait with no publication on record always counts.
- `pull_request.rerun_checks` (new, synchronous) reruns the failed GitHub
  Actions workflow runs of the pull request head and records that head's
  checks as pending again. It answers `requested`, `nothing_to_rerun` or
  `refused` (`no_pull_request`, `unknown_task`, `unreachable`). A requested
  rerun starts a new run: the next wait on that head counts again.
- `work.read` 2.14.0 facts add `check_runs` and `checks_log` (the excerpt of
  the failed head's logs, `""` otherwise). `project_facts.max_check_runs` is
  S7a's Setting. `project_facts.longest_check_wait_ms` is the delivery limit
  that bounds every check wait; both shipped playbooks pass it as the wait's
  `deadline_ms`.

Any other command from such a run, or one naming another task, is refused
`unknown_task`.

A retained result that is still the task's to deliver owns the task's
branch, pull request and lease. While one exists, a check run's
`branch.publish` and `pull_request.open` are refused `unknown_task` and its
`pull_request.await_checks` answers `closed`, before any publication, pull
request or wait starts (`aq_delivery::commands::CheckRunRefusal`).
Task 312c8c59: on 2026-12-25 a running attempt's check run published its head,
opened draft #1145 described by an older attempt's result, and waited on its
checks.

**The rule (task 76596966).** A check run is refused while a retained result
of the task (a launch failure aside):

- is still deliverable: its attempt holds the task, or no other attempt holds
  it (typed code `check_run_retained_result`); or
- still has a delivery operation running, for example a check wait or a
  merge of the earlier result that has not completed yet
  (`check_run_delivery_running`).

Otherwise the check run proceeds. This covers a send-back or a `task.retry`
whose replacement attempt now holds the task, including a result AQ already
settled automatically (for example `rework_required` after
`workspace_expansion`) and released.

Why this is safe for the earlier result:

- Delivery acts on a result only while its attempt holds the task
  (`DeliveryPort::lock_current`, `pending`).
- `task.delivery.release` refuses a retained result once a newer attempt has
  started (`delivery_result_superseded`).
- A delivery operation that is still running blocks the check run until it
  completes.
- The check run publishes only the task branch the running attempt pushed. It
  never touches the earlier result's retained source
  (`aq.git-task-ref/<result>`), its decision or its settlement.
- It never reuses a pull request a finished result left
  (`retired_pull_requests`).

Before this rule, any retained result refused every later check run, with no
reason anyone could see. Agents of replacement attempts on aq-worker tasks
91338770 and 574a05bd could not run hosted checks at all (2026-12-28).

**The refusal names its cause.** Every delivery command the host refuses
before it starts anything records its cause with the refused effect
(`refusal_cause`, private to the host and never replayed to the engine): the
class, the code, a detail naming the result, attempt or operation in the way,
and the next action. This includes a check run's refusals
(`check_run_retained_result`, `check_run_delivery_running`,
`check_run_unserved`) and a delivery run's `unknown_task`, `unknown_project`
and `no_branch`. `playbook.inspection.run` shows it as the effect's
`rejection` (with `detail`) and, when the run ended without a successful
verdict and the engine gives no reason, as the run's `reason`.

The agent's `playbook.run.show` and `playbook.run.wait` answer carries
`cause` (`step`, `command`, `status`, `class`, `code`, `required_action`,
`detail`) for a `refused` or `closed` run too, not only for a failed one. For
`check_run_retained_result` the next action names the result:

1. Hand in without hosted checks, or ask a supervisor to look at the result
   in `task.delivery.show`.
2. Once a newer attempt holds the task, the supervisor can settle the result
   as not deliverable with `task.delivery.settle`, or let its delivery finish
   it.
3. Then start the checks playbook again.

For `check_run_delivery_running`, wait for the named operation to complete,
then start the checks playbook again.

A check run's draft is described by a fixed note
(`CHECK_RUN_BODY`), never by a result. When delivery publishes a result over
such a draft, it first sets the draft's description to that exact result's
conclusion, then marks it ready. Every delivered pull request is described by
the result whose head it publishes, never by the task's latest report. The policy (limit, rerun once, the wait, the answers) is the
playbook's Markdown below; the server only provides the commands and facts.

## The Markdown

```markdown
# Run a task's checks

A task's agent starts this playbook with its task id to run the project's
required checks on the task branch before it hands in. Read the task and its
project's facts. Stop with limit when max_check_runs is not 0 and check_runs
has reached it. Stop with unconfigured when required_checks is unset, and
with no_checks when the list is empty.

Publish the task branch's current head. When that head's checks already
failed, rerun its failed jobs once; both answers go on. Make sure a draft
pull request exists, then wait longest_check_wait_ms (the project's facts)
for the required checks. The host ends that wait itself: allow six hours for
its answer.

Answer passed; checks_failed with the failed check names and the log excerpt
read from the task's facts after the wait; conflict when the branch does not
merge with the default branch; closed when the pull request was closed;
pending when the wait or an operation did not finish; refused when the branch
could not be published or the pull request opened.
```

## Cases (sealed with the playbook)

| Case | Situation | Ends |
| --- | --- | --- |
| `passed` | The head passes. | `passed` |
| `checks-failed` | A required check fails; the reread facts carry the log. | `checks_failed` |
| `rerun-failed-head` | Same head as a failed run: rerun once, then pass. | `passed` |
| `conflict` | The branch does not merge with main. | `conflict` |
| `pending` | The wait times out. | `pending` |
| `long-wait` | `longest_check_wait_ms` is two hours: the wait asks for two hours. | `passed` |
| `repeated-wait` | A second wait on a head whose first wait timed out; `check_runs` stays 1. | `passed` |
| `limit` | `check_runs` 5 of `max_check_runs` 5. | `limit` |
| `unlimited` | `max_check_runs` 0. | `passed` |
| `unconfigured` | No required checks configured. | `unconfigured` |

To change the shipped Markdown or cases: `cargo test -p aq-playbook-authoring
--features scoped_playbooks,project_environments --lib dump_shipped_drafts --
--ignored`, edit `target/reseal/<id>/`, then run `reseal_shipped_defaults` the
same way; `shipped_artifacts_match_markdown_and_cases` checks the result.
