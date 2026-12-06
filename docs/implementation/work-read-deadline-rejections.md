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
