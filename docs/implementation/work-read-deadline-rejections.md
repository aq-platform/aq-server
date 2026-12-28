# work.read rejected before delivery opened a pull request

Task 3132fa68. On 2026-12-06, after 06:00 UTC (server 1c0412337b, runner
7e1d8b9), the delivery `work.read` of AQ Worker task e7068341
(result ef88c769) was rejected twice: once on the first `result_ready` run
and once on the automatic repeat. Each time the run failed, and no delivery
decision or pull request followed. Routing reads were rejected during the
same window.

## What the code shows

- `work.read` is a catalog `observation` (effect and recovery) with a
  10 s deadline. Neither the delivery read (`read_delivery`) nor the
  routing read writes anything outside the host's own transaction.
- The engine stamps `dispatch` and `operation_rejected` with the single
  `now_ms` it read before its dispatch transaction (`dispatch_next`).
  That is why both have engine time 1796537945747. The host's own time
  is not in any engine receipt.
- The host checked the deadline twice. `begin` refuses an intent whose
  deadline has already passed (`Error::DeadlineExpired`,
  "command deadline expired before host dispatch"). `commit_fresh`
  checked it again after the reads and, if it had passed, rolled the read
  back and answered **`Error::Forbidden` ("playbook_scope_refused")**.
  That is the stale-authority answer, but the actual cause was the clock.
  Both answers become `DispatchResult::Rejected`, so the run fails and
  delivery repeats the result after `decision_repeat_ms` (120 s), where it
  meets the same deadline.
- The owner's sample fits this. Rejected reads had about 4.2 to 4.7 s of
  their 10 s left at engine dispatch; reads that succeeded had about 9.8 s.
  With storage latency, a host that starts with 4.6 s left can still be
  reading when the deadline passes.

The live server log line "playbook host rejected a command" holds the exact
reason for the live rejections. This change could not read it, so whether
they failed at `begin` or at `commit_fresh` is not decided here.

## Change

- `commit_fresh`: if a command is an observation in both effect and
  recovery, and `begin` accepted it before its deadline, it settles even
  when the deadline passes while it is still reading. It changed nothing,
  and a retry, restart or reconcile gets back the row it retained. The
  grant expiry is still checked at commit. An intent whose deadline has
  passed before the host starts it is still refused (`DeadlineExpired`).
- Any other command whose deadline passes before its row commits gets the
  new `Error::DeadlineElapsed`
  (`aq_playbook_host::HOST_DEADLINE_ELAPSED`,
  "command deadline elapsed during host dispatch") instead of
  `Forbidden`. It is still a rejection. Routing does not retire a run on
  this reason, because the host had already started.
- `Error::class()` names each host error as one of
  `timeout | stale_authority | unavailable | permanent`.
  The rejection log line now carries `class`, the engine's
  `deadline_at_ms`, the host's `received_ms`,
  `remaining_at_receipt_ms`, `now_ms` and `host_ms`. It carries no input,
  output or session data.

## Reading a rejection

| `class` | `reason` | Meaning | Action |
| --- | --- | --- | --- |
| `timeout` | command deadline expired before host dispatch | The host got the intent after its deadline: the engine or driver was late. | Look at engine and storage latency. Delivery repeats the result. |
| `timeout` | command deadline elapsed during host dispatch | A mutation outlasted its deadline. Its row was not recorded. | Host latency; check the external effect before any retry. |
| `stale_authority` | playbook_scope_refused / playbook_runtime_fenced | The grant (revision, expiry, revocation) or the runtime owner refused. | Change the grant or the runtime owner. Waiting does not help. |
| `unavailable` | playbook_capacity_exhausted / playbook_storage_unknown | Storage or a service did not answer. | Retry once storage has recovered. |
| `permanent` | playbook_invalid_request / playbook_identity_conflict | The request is wrong. | Fix the source or catalog. |

## Not done here

- Surfacing repeated rejections of one result to the supervisor within a
  bounded time. Delivery still repeats a failed result run every
  `decision_repeat_ms` and has no cap and no notice.
- Shortening the engine-side delay between intent and dispatch (runner
  7e1d8b9 storage transactions). A read that reaches the host after its
  deadline is still refused.
- The protected CI run and a host rollout check with a fresh or still-pending
  native delivery. Original worker production replay stays held under task
  7b6d5aa9.

## A read handed over after its deadline (task 8b2822d4)

On 2026-12-28 between 08:31 and 08:48 UTC (server 1fee7d8a), the host
refused dispatched `work.read` commands with `timeout` /
`deadline_expired_at_host`. It answered each one in 125-230 ms
(`host_ms`), but received it after the deadline: `remaining_at_receipt_ms`
was -32, -435, -1047, -2799 and -5879. A hosted `checks` run ended
`failed` with no output. Two delivery runs of task 00a7fd1e ended at their
read, and the second held the result as `delivery_read_failed`.

### Where the time goes

The engine refuses a command whose deadline has passed by its own clock
when it selects the command (`prepare_dispatch` in `dispatch_next`,
"command deadline expired before dispatch", code
`deadline_expired_in_engine`). So a negative `remaining_at_receipt_ms` can
only build up after that check. In that window the engine commits its
cancellation preparation and its dispatch preparation (each a namespace
load and commit), and it authorizes the grant (`Host::authorize`, a server
transaction). Only then does it call the host. With -5879 ms, at least
5.9 s passed in that window. It is DB work done before handoff, not the
dispatch queue or the host. A `pull_request.await_checks` that arrived
with 51 s of its 60 s left shows the same cost before handoff, roughly
9 s from issue to receipt. With 60 s that cost fits. With the 10 s
`work.read` budget it does not.

The fixture test
`read_recovery::a_read_handed_over_after_its_deadline_still_answers_its_run`
reproduces the production signature. It holds the engine's dispatch
receipt insert at an advisory-lock fence while the clock passes the
deadline. The engine's `dispatch` receipt is before the deadline, and the
host's `received_ms` is after it.

### Change

- `begin` still refuses a fresh mutation whose deadline passed before the
  host received it (`DeadlineExpired`). A pure observation (`work.read`,
  `context.read`, `operation.get`: effect and recovery both
  `observation`) that the engine handed over is now read anyway. Its
  time counts from the handoff, and the run gets its answer.
  `commit_fresh` already let an observation settle past its deadline. The
  host logs one warning per such read: "playbook host read an observation
  the engine handed over after its deadline", with `deadline_at_ms`,
  `received_ms` and `late_ms`. It is the evidence for this delay from now
  on.
- Such a read is not a host timeout. Nothing is refused or counted as a
  read that ended without an answer, so `delivery_tasks.read_closed_runs`
  is not raised and no `delivery_read_failed` hold follows. A held result
  leaves that hold at its next read that answers (`read_answered`).
- An agent's `playbook.run.show` and `playbook.run.wait` of a finished run
  without a verdict (status `failed` or `cancelled`, or outcome `failed`
  or null) now carry `cause`. It names the last command the run could not
  complete: `step`, `command`, the engine `status`, and the typed `class`,
  `code` and `required_action`. The host's recorded cause comes first.
  Otherwise the engine receipts separate `deadline_expired_in_engine`
  (never handed to the host) from `operation_deadline_elapsed`.

### Not done here

- Shortening the engine's own commits before handoff. That needs a change
  to the vendored runner. A command the engine itself finds expired at
  selection still ends its step through `on_error`. For agents it is now
  reported with a typed cause.
