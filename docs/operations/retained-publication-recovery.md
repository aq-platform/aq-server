# Inspect and recover an exact retained-result publication

This procedure preserves the worker's result and every original publication
identity. It does not authorize a live reconciliation, a retry, a permission
change, acceptance, release, merge or deployment. An operator must separately
authorize use of the recovery command after ordinary review and release checks.
No command in this procedure sends `publish` or `operation.resolve`.

The commands are available in every server build. An owner,
or a supervisor through the owner bridge, may
inspect/reconcile. A project supervisor is restricted to its own project path.
Agent grants are unchanged. The configured `source_retention.git_socket` must
reach the **original** aq-git installation; a supervisor-host `operation.show`
is a different journal. Its `not_found` says nothing about the push.

## Bind a reported central receipt before first publication

In the reported G11b case, the success report named a central import in
`source_receipt_ids` and carried no push headers. The server wrote the
`delivery_pushed_results` row only when it confirmed push headers, and
enrolled settlement and publication both read their retained head from that
table. The phase registry refresh path validated and stored the report and
its stopped origin through the common report owner, leaving the central
receipt unbound to delivery.

Migration 0240 adds the receipt link to `delivery_pushed_results`. The
common report writer binds the first confirmed checkpoint named in a
successful delivery report when there is no recorded push or push conflict.
The receipt must match the attempt, launch binding and admitted source.
The delivery host publishes a candidate at that exact checkpoint under
the existing forge lease.

For an older, still-held result where `result.publication.show` replies
`exact retained result not found`, an authorized owner or project supervisor
can repair the binding and queue first publication with the recorded project,
repository, report and revision. Use a fresh operation UUID and preserve it
for retries of the same request.

```sh
aq run result.publication.redispatch \
  --param project_id="$project" \
  --param repository_id="$repository" \
  --param report_id="$report" \
  --param revision="$revision" \
  --param operation_id="$operation" --json
```

The response returns `state: "queued"` and the bound checkpoint identity.
Use `result.publication.show` to follow the delivery host's first dispatch.
The report and its revision are reused. Git must still be able to resolve
the retained checkpoint, and the normal delivery holds and forge lease
apply. A missing or unconfirmed receipt leaves the result unavailable.

## Read the original request and journal

First read `result.review.show` for the exact report digest. That authenticated
read confirms the project's retained repository, base and commit; it does not
prove publication or acceptance. For the reported incident those are:

- Project: `a22afccc-d61a-5f77-aef8-9fd73311c68a`.
- Repository: `97a459e3-e35f-5af0-85c0-1c095b50519c`.
- Task: `b57bd9b1-983d-43ef-abbf-2798cb829cfc`.
- Attempt: `a80becbb-b786-5e71-adcc-d248ea83e969`.
- Result: `68d19730-4db8-4668-855b-d3e9572d5050`.
- Revision: `f4b26ac1956b58997c0faca587f675453b20c9fb127da61dbf701b038f2b7b19`.
- Retained commit: `ac8b015d6dfaaa0aa7850d2e7ff13a2d20285cdd`.

Use the following read separately for each original operation, including
`dfd8cb53-9b5e-833c-bfe8-f32b36408c66` and
`de4542bf-b430-8e57-a85e-9eb6f957679d`:

```sh
aq run result.publication.show \
  --param project_id=a22afccc-d61a-5f77-aef8-9fd73311c68a \
  --param repository_id=97a459e3-e35f-5af0-85c0-1c095b50519c \
  --param report_id=68d19730-4db8-4668-855b-d3e9572d5050 \
  --param revision=f4b26ac1956b58997c0faca587f675453b20c9fb127da61dbf701b038f2b7b19 \
  --param publication_operation_id=dfd8cb53-9b5e-833c-bfe8-f32b36408c66 --json
```

Keep subsequent identities separate as well: owner evidence also names
`32c10a25-caef-8882-b3f2-20d3f0aa933b`,
`b46211d8-3123-8705-a756-63ba482a75b0`,
`f7f30714-360d-84d3-9506-94aaf6d76f42` and
`72024a5d-7cd8-8af6-a442-9b4d0ac8c0a2`. The latter two have reported
delivery-host-unreachable responses; these establish neither remote rejection
nor acceptance. They do not replace either original operation.
Owner relay additionally names `99d24e83-7f55-885c-ae51-bcf0fb493c58` for
the same retained result with an unreachable report. Preserve it separately.

A separate evidence case relayed by the owner concerns task
`a3c72f06-d1a6-428e-bf67-b0f1c734a8c9` v5, attempt
`0d6984eb-3e1e-59b4-8751-ffb13010a800`, result
`da345d71-4294-4fe8-8ab8-3bdf70fc8f25` at revision
`332b46d7252409a9a4b1d1e0963fca467213f8b1a92598df212449391add4e12`,
retained commit `3bed9a998cd64766f0cdcd0f0da636af21f66da3`. Its original
`3eed25ec-1f83-850e-b983-b0a718b1e9f5` and later
`baf61f21-bce8-8713-a57c-74aed3f3212b` operations must be read under that
task/result's own binding, never through the b57 result above. Reported remote
refusal and empty receipt lists do not establish a shared cause. Repository
binding/generation, original journal and runtime capability still need supported
authenticated verification. This evidence record authorizes no work on that
task or live action against either publication.

The list returns at most 25 original/subsequent operations. Follow `next_after`
with `--param after=UUID` until it is null. UUID pagination does not reorder or
replace historical identities. Selecting one operation additionally reads its
private aq-git journal with `operation.show {target_operation_id}`. The bridge
checks the payload digest, repository and binding generation, source ref and
expected source commit, target ref and original remote-head lease. A mismatch
refuses disclosure of the publisher record. Only bounded protocol fields and
allowlisted diagnostics are returned, never raw journal state, stderr, remote
messages, hooks, credentials or arbitrary metadata.

`classification_capability` reports the actual runtime capabilities response,
not a source-version claim. The token must appear in the protocol-v1
`capability_tokens` array (`$.result.capability_tokens` in the wire envelope).
Without `publication_rejection_classification_v1`,
classification is unsupported; a missing historical classification is
`not_recorded`. An old `remote_rejected` diagnostic alone does not establish
which permission or remote rule caused the refusal. The operator must inspect
the original installation and decide any narrowly scoped permission or policy
correction. These tools cannot make that change. Ambiguous acknowledgments
remain indeterminate, with no inferred rejection class.
Unknown phases are returned as null. Future recorded rejection-class values are
reported as nonactionable `unknown`; absent historical fields stay unrecorded.
The frozen target projection contains only its validated repository ID and
binding generation; forge labels and the rest of the stored request stay private.
An original successful journal read includes a bounded `receipt` with verified
target/old/new/time for `applied`, or observed head/time and no causation claim
for `already_present`. The latter may identify a later head containing the
candidate, as attested by the bound original publisher. Recovery preserves that
observed head separately from the retained result commit. Invalid or missing
acknowledgments never create receipts, and returned timestamps are normalized.
Only a completed original journal with no recorded error can attest success or
definitive rejection. A result accompanied by an error remains indeterminate,
without a receipt, rejection reason or rejection class; failed records and
invalid success acknowledgments also remain indeterminate. Error codes are
allowlisted and the journal's raw error text is never disclosed. Such evidence
does not permit another push or release a hold.

## Recover a receipt after separate operator authorization

Use `result.publication.reconcile` with the same project, repository, report
and revision, `publication_operation_id` set to the original publication, and
a fresh `operation_id` for the recovery. Preserve all request bytes and that
recovery UUID on uncertain transport. Inspection of the selected original also
returns its latest retained recovery receipt. Repeating the recovery request
returns its immutable receipt; changing its identity conflicts. Use a new
recovery ID for a later observation after an earlier held observation.

The server freezes the original journal generation before calling
`operation.reconcile` with the original repository/binding and
`{target_operation_id, expected_generation}`. Even if the response or database
receipt is lost, the request and generation survive. Only pending
`dispatched`/`indeterminate` publications qualify for reconciliation. It is an
observe/fetch operation; the original publication is never sent again.
An already validated successful original receipt is recovered directly.
`already_present` is recorded without a causation claim. A changed, absent or
unobservable remote remains held and uncertain. Contradictory reconciliation
responses containing both an unresolved outcome and a resolution remain uncertain.
A definitive rejection stays
held with its bounded diagnostic and required operator action.

### Settle a push that landed while the publisher was unreachable

Incident 2026-12-07 (aq-git transport down about 10:10-11:15Z). A publish can
land on the forge while its client sees only a transport failure, and the
original journal can stay unreadable afterwards: `operation.show` fails, so
the selected publisher reads `state: "unavailable"`. That evidence alone
proves nothing, and before this change reconcile held every such operation as
`publisher_inspection_required` while `result.publication.redispatch` refused
the same result as "already published", so its `publication_stuck` hold never
ended.

When the publisher journal does not prove the publication (unavailable,
refused, a definitive rejection or a held aq-git reconciliation), reconcile now
settles it as `published` when the exact retained commit is already proven:

- `observation.receipt: "aq_receipt"`: AQ already holds the proof that
  redispatch refuses as "already published" (a published recovery receipt of
  the exact head, a recorded outside merge of it, or the host's own completed
  `published` `branch.publish` of the result at that head); or
- `observation.receipt: "forge_branch"`: the forge's task branch `aq/<task>`
  is at exactly the retained result commit (a read; nothing is pushed).

The receipt keeps the journal-only answer under
`observation.journal_observation` and makes no causation claim. Recording it
lifts the result's `publication_stuck` hold, as a redispatch or a recorded
merge does; other holds stay. The host's own duplicate `branch.publish`
observation uses the same rule, so later announcements answer `published`
without another push. A branch that is absent or at another commit, or a
forge that cannot be read, stays held as before. An unavailable publisher
now also names which read failed in a bounded `failure` field
(`git_transport`: aq-git did not answer; `git_protocol`: the answer did not
match the original request; `git_error`: aq-git answered with an error such
as an unknown operation). A `git_transport` failure after the outage means
the transport path is still faulty, not that the code is missing.

**One-off step for aq-worker task `cd1a4561`** (result `666b3b3d`, revision
`cc7b7eb2`, retained commit `67ae24b2` on
`aq/cd1a4561-03c4-5988-a392-c403196b2f07`). The stall ladder does not run
reconcile on its own for a `publication_stuck` hold (that hold's mechanism is
the host's own forge observation), and this result was held before the
upgrade. After the upgraded server is deployed, an owner or the aq-worker
project supervisor runs reconcile once, with a fresh `operation_id`, against
any of its refused publications (for example `1b4244a7`). Take the full
project, repository, report, revision and operation UUIDs from
`result.publication.show` for that result:

```sh
aq run result.publication.reconcile \
  --param project_id=PROJECT --param repository_id=REPOSITORY \
  --param report_id=RESULT --param revision=REVISION \
  --param publication_operation_id=REFUSED_PUBLISH_OPERATION \
  --param operation_id=$(uuidgen) --json
```

Expect `observation.state: "published"` with `receipt` set to `aq_receipt`
(redispatch already refuses this result as published) or `forge_branch`. The
hold is then gone, and the ordinary timer announces the result again, whose
next `branch.publish` answers `published` from the receipt and goes on to the
pull request. Task `3944b847` then stops waiting on it. If the run is not
picked up, re-send `aq.work.result_ready` with `playbook.event.retry`. If the
answer is still `held`, read `publisher.failure` and the forge branch before
deciding anything else.

Migration 0189 records immutable dispatch fences, frozen recovery requests and
receipts. It fences existing publication intents before the upgraded driver runs.
New dispatches are reserved only after read-only PR preflight succeeds. Historical refusals remain intact. New publication UUIDs cannot evade
the exact-result dispatch fence. A recovered receipt can re-enter the existing
result-ready/delivery path, where ordinary checks, review and settlement gates
still apply. Recovery does not change source retention, report bytes, budgets,
dependencies, holds or human decisions, except that a published receipt ends
the result's `publication_stuck` hold. There is no forced-publication or
permission-override parameter. A refused push is sent again only as described
in "Re-dispatch a publication whose push never landed" below.
An exact retained-result publication encountering `operation_indeterminate`
returns the bounded `publication_indeterminate` diagnostic. It never resolves a
blocking publication, even when its remote head still equals the old lease, and
never redispatches as a side effect. An unchanged head does not prove the
original push had no effect. Receipt observation preserves the original hold
until separately authorized recovery through the bound journal.
Only a terminal refusal explicitly recorded by the upgraded host as
`publication_not_dispatched` proves read-only preflight stopped before Git.
That refusal does not consume permission for the first dispatch. An existing
dispatch marker still wins, and historical refusals without that proof stay
fenced. This distinction does not authorize a retry of a dispatched publication.

## Re-dispatch a publication whose push never landed

Migration 0212 adds one exception to "never sends `publish` again" (live
2026-11-30: museum M02 was refused 403 times in 14 hours as a duplicate of a
first push that never landed). A later `branch.publish` of the same result
sends the **same exact commit under the same lease**, as its own operation,
when either holds for the result's current dispatch:

- **Proven not landed.** The dispatch's aq-git journal is terminal (`complete`
  or `failed`) without a publication receipt, and the forge's task branch still
  equals the lease (absent when the lease is none). The host records a
  `not_landed` re-dispatch before calling Git. A dispatch that did land still
  recovers its receipt by observation, without a second push.
- **Authorized.** An owner, global supervisor or the result's project
  supervisor ran `result.publication.redispatch`:

  ```sh
  aq run result.publication.redispatch \
    --param project_id=PROJECT --param repository_id=REPOSITORY \
    --param report_id=RESULT --param revision=REVISION \
    --param operation_id=$(uuidgen) --json
  ```

  It records an authorization bound to the current dispatch and lifts the
  result's `publication_stuck` hold; it pushes nothing itself. The next
  `branch.publish` of the result consumes it (an `operator` re-dispatch).
  Repeating the operation ID returns the same receipt; another ID for the same
  dispatch conflicts.

When `result.publication.show` returns `operations: []`, use the same command
to queue first publication of a current eligible result. The receipt has
`state: "queued"` and `publication_operation_id: null`. The active delivery
playbook receives a fresh `aq.work.result_ready` event and uses the ordinary
publication preflight and lease. Reuse the request and its operation ID on
uncertain transport. AQ records one first-publication request per result and
uses the existing dispatch fence to prevent duplicate pushes. The receipt
itself never changes; `result.publication.show` lists each request under
`redispatches`, with `state: "dispatched"` and the `publication_operation_id`
of the operation that carried it out once there is one. If the fresh event's
run ends without requesting the publication and its end is never on record
(an engine restart), the result is announced again after Settings
`delivery-limits.longest_check_wait_ms` plus `decision_repeat_ms`.

Only an announcement of a result whose attempt holds the task, with no
delivery decision, carries a queued request. While the request is queued, the
attempt keeps its claim: the task waits as
`replacement_publication_redispatch_pending` and is not replaced. When no
announcement can carry the request any more, `result.publication.show` lists it
as `state: "refused"`, with `refusal_reason` and `refusal_detail`:

- `refused_before_dispatch`: the latest publication of the result since the
  request was refused before it reached aq-git. The detail names that
  operation and its reason. A later publication can still carry the request.
- `delivery_decision`: delivery recorded a decision on the result since the
  request. The detail is the decision.
- `attempt_released`: the result's attempt no longer holds the task.

A result with no delivery decision whose latest publication was refused before
dispatch as `unreachable` also keeps its attempt's claim
(`replacement_publication_unreachable`). A new attempt publishes to the same
place, so AQ does not start one by itself. Fix the target, then run
`result.publication.redispatch`, or retry the task as owner; a retry records an
override for the attempt and replaces it (task
0890c907-cb15-4970-91bc-20261210e734).

The dispatcher (the `aq.work.result_ready` emitter of each driver quantum and
the delivery operation runner) logs under the target `aq_delivery_dispatch`:
one tick per pass (`aq_delivery_dispatch::tick`, DEBUG, counts of due, waiting,
announced, skipped and failed results), each claimed result (INFO, with its
task, result, event and any queued redispatch) and each failure (WARN).
`platform.diagnostics` returns them under `delivery_dispatch` (`ticks` and
`lines`). A result whose check, Graph read or event fails, or whose Graph task
is no longer active, is skipped and goes behind the others; it no longer stops
the announcement of every other result.

Each re-dispatch replaces exactly one dispatch (`retained_publication_redispatches`
is an immutable chain from `retained_publication_dispatches`); aq-git's lease
still refuses to overwrite anything else. When neither holds, the host refuses
with `reconciliation_required` as before, and after Settings
`delivery-limits.publication_refusal_limit` (default 5) host observations of the
same dispatch it stops: it records a delivery hold with reason
`publication_stuck` on the result, which ends its announcements and reaches the
project supervisor (`supervisor_hold_waits`) with the redispatch command named.
Automatic `not_landed` re-dispatches since the last authorized one are bounded
by the same Setting.

## Re-lease a conflicted publication onto the forge branch head

A result held on `publish_conflict` stays held while its recorded lease names a
head the forge branch has left. `result.publication.redispatch` pushes again
only under that recorded lease, and `result.publication.reconcile` cannot prove
a push that never landed. In task 27ccd63b the lease named 44056beb, the forge
branch was at 727a9dc7 and the retained head 18f8fa48 existed only in central
aq-git, so its ancestry could not be checked from outside.

The owner, global supervisor or project supervisor can run
`result.publication.re_lease` for the exact result (task 384d1ac2):

```sh
aq run result.publication.re_lease \
  --param project_id="$project" \
  --param repository_id="$repository" \
  --param report_id="$report" \
  --param revision="$revision" \
  --param operation_id="$operation" --json
```

The command reads the forge task branch head, then asks central aq-git
(`contains`, strict commit ancestry) whether the retained head descends from
it. When it does, the command records that head as the result's new lease
(`retained_publication_leases`, committed before Git is called) and publishes
the exact retained commit as a fast-forward of it. The aq-git request carries
no `update: replace`, so a remote that moved, or one that is not in the retained
head's history, is refused. Nothing is forced. The receipt
(`retained_publication_lease_receipts`) is a publication receipt of the result
and the task's lease for later publications. The hold stays, and delivery's
next recheck of the `publish_conflict` hold resumes the result. An open pull
request of the branch follows the new head.

The command refuses with a typed error code, and the message names the forge
branch head and the retained head:

- `retained_head_not_descendant`: the retained head does not descend from the
  forge branch head, or central aq-git does not have that head. Nothing is
  recorded or pushed.
- `forge_branch_absent`: the forge has no task branch.
- `forge_branch_at_result`: the forge branch already has the result; the
  recheck resumes delivery.
- `forge_branch_moved` or `not_fast_forward`: the lease was recorded, but the
  forge branch moved before the push, or the push was refused as not a
  fast-forward. Run the command again with a new operation ID.

Repeating the operation ID returns the same receipt, or retries the push under
the lease that operation recorded. Only a result held on `publish_conflict`,
with no publication in flight and not yet published, is eligible.

## Recover from a permanent playbook host refusal

Use `result.publication.show` for the exact report and revision. The
`host_refusal` field gives the host's class and code, for example
`permanent` and `identity_conflict`. When delivery can retry the result,
a permanent refusal records `delivery_decision.reason = publication_host_refused`
and stops result-ready announcements. The decision also gates new attempts
after a claim release until an explicit operator disposition. The
`waiting_events` field lists any current result-ready outbox event that is
queued or that the engine has accepted but still needs to fan out. Use its
`event_id` with the existing playbook event controls where authorized.

For `identity_conflict`, check the active delivery artifact's
`branch.publish` contract against the namespace catalog. The checked-in
catalogs 2.3.0 (`8ec04dff…`), 2.10.0 and 2.11.0 have the same contract.
The playbook runner derives the intent key from the run, step,
visit, loop positions and retry attempt. The server's request digest also
binds the command contract, input digest, authority and absolute deadline.
The runner's clock rebase can cap an existing intent's deadline while
preserving its key. If the host has retained a request under that key, a
different deadline alone is enough to produce `identity_conflict`. The server
checks the digest before it freezes the retained head and Git lease
(`expected_old`).

If the active artifact has a different contract, the global supervisor can run
`aq run playbook.source.author --param source_id=delivery --json` and verify
the new active artifact's contract against the host catalog. Check the
original publisher journal when a publication operation exists. Once the
cause is resolved, use `result.publication.redispatch` with the same report,
revision, and repository and a fresh operation UUID. An operator redispatch
lifts the host-refusal hold and uses the normal publication fence. For a
result with no previous dispatch, it queues a new result-ready event and
therefore a new playbook intent.

## A result whose delivery runs end at their read step

A delivery event run whose `work.read` gets no answer ends at that step.
This happens when the host refuses the read, or when recovery closes it after
an `unknown` answer and the engine cancels the run. Each such run raises one
supervisor finding per task and step (`internal_tasks` cause
`playbook_run_closed:work.read:<step>`). The finding names the task, the
first run and the cause. The next announcement comes after the decision repeat
(`delivery-limits.decision_repeat_ms`). If that run also ends at its read,
`result.publication.show` gives `delivery_decision.reason =
delivery_read_failed`. The decision's `detail` names the latest run, the step,
the class and code, and the count of consecutive runs. This hold does not gate
new attempts. The held-result recheck announces the result again once per
decision repeat. The first read that answers ends the hold, and the playbook
decides as usual, with no hand step. When the code is a `read_failed_<step>`
code, find the server log line `delivery work.read failed at a host step` for
the task. That line names the server step that fails.

## Resume a dispatch that stopped at its pre-dispatch intent

Task 118ca164 (live 2026-12, worker task cd1a4561, result 666b3b3d): the
result's first dispatch reached aq-git, which journaled the publish intent
(`status: pending`, `phase: intent`) and stopped before the push. Six later
publications were refused `reconciliation_required`, and the result was held
as `publication_stuck`. The supervisor reconciled the latest operation, which
had no journal. Only an operator's replay of the original aq-git request
(the same operation UUID, source and target ref, commit and absent-branch lease)
completed it. Even then no pull request was opened until the operator opened one.

A publication with Git LFS objects uploads them before it dispatches. If that
upload fails, its journal stays pending at `phase: lfs_range_validated` without
an error, so the cause comes from the failed reply. The operation then stays
`running` with `lfs_publication_wait`, and the host sends the same aq-git request
again every `github_poll_interval_ms` until the upload succeeds. This phase counts
as a pre-dispatch intent below.

Journal reads now report `phase: "intent"`, and an aq-git `operation_not_found`
reads as `state: "absent"` instead of `unavailable`. When the selected journal
proves nothing (a pre-dispatch intent, absent or unreadable), the host's
duplicate `branch.publish` and `result.publication.reconcile` read the journal of
the result's **current dispatch** instead:

- An applied receipt there (for example after an operator's own replay) is
  consumed as the receipt. Nothing is pushed.
- A pre-dispatch intent there is resumed by sending that dispatch's original
  aq-git request again: its own operation UUID, the target's repository and
  binding generation, the task branch, the exact commit and the dispatch's
  recorded lease. The journal must name exactly these. Every other
  `branch.publish` of the result (at most 25) must have no aq-git journal or a
  definitive rejection. A second intent, a dispatched, indeterminate, unreadable
  or published peer, or more operations than the bound, leaves the result
  refused as before. aq-git's idempotency key and its own durable `dispatched`
  phase still apply, so a dispatched intent is never sent again. Nothing is
  forced. Only the journal's applied receipt, read back afterwards, proves the
  publication.

Each observation names this evidence under `dispatch` (`operation_id`, `resumed`,
the `intent` journal and the resulting `journal`). An observation that proves the
exact commit is published lifts the result's `publication_stuck` hold
(`hold_cleared: true`). The ordinary timer then announces the result again, and
its run reuses the receipt and opens or finds the task's pull request.
Concurrent reconciliations of the result serialize on its attempt lock, and
only the first resumes the intent.

## A published result whose pull request was never opened

Task 2c3d4e5f (live 2026-12-06, canary result 1ae25abf): a publication
operation completed `published` after the run that asked for it had stopped
waiting for it (its join deadline passed while the operation runner stalled).
No run went on to `pull_request.open`, and the task stayed held as
`result_ready` with the wake `delivery_reconciliation`. The next run's
duplicate `branch.publish` looked only at aq-git's journal and observation
receipts, and was refused `reconciliation_required`.

The host's own retained `published` completion of the exact result is now a
receipt: a later `branch.publish` of the same task, project, attempt, result,
commit and frozen publication target answers `published` at once, without
observing aq-git and without pushing. Recovery needs no command: the ordinary
timer announces the result again (Settings `delivery-limits.decision_repeat_ms`
after the last announcement, once its run has ended), and that run reuses the
publication and opens or finds the task's pull request (`open_or_find`, or the
recorded pull request). Repeating it pushes nothing and opens no second pull
request. `result.publication.redispatch` still refuses a result that is
already published.

While a result is in that state, the task read's `result_ready` wait carries
`reason_code: "published_without_pull_request"` and names the publication
operation and commit. The operation runner logs each answer under
`aq_delivery_dispatch` (INFO `delivery operation answered`, with the command,
outcome and diagnostic code), and a reused publication logs
`reason=published_by_host_operation`; `platform.diagnostics` returns both under
`delivery_dispatch`.

## A project stops during a pull request check

Stopping a project disables its delivery target. A check already tracking a
specific pull request waits for the same target to return. AQ makes no
forge calls for that check while the target is absent. The original deadline
still applies. If it expires, the wait answers `timeout`.

Older hosts sometimes answered `closed` when a project stopped. If the task
shows `pull_request_closed` while GitHub still shows the original pull
request open, check the App's access to branch rules, checks and commit
statuses. Restore access and enable the same project with its original
repository binding. Keep the original branch, pull request and result.

AQ checks the project history for a stop between the last open, pending
observation and the premature closure. Recovery requires the same repository
generation, target, pull request and published commit, a successful retained
result, fresh passing checks and an open mergeable pull request. A changed
head, a previous merge command or an independent task hold prevents this
recovery. The normal delivery playbook reuses the publication receipt and
finds the existing pull request. All merge checks and approvals still apply.

## A new result on a branch whose earlier pull request already finished

Task 5e6ef613 (live 2026-12-08, task 25a7152b, result 4986698e): an earlier
attempt's pull request #442 for `aq/<task>` was merged on 2026-12-06. A later
retained result of the same task was frozen for `branch.publish` with that
pull request and a lease (`expected_old`) that was not the forge branch's
head. The read-only preflight saw a merged pull request at another head and
refused `no_branch` with diagnostic `publication_not_dispatched` on every run,
18 times or more. Those refusals never reached aq-git, so the dispatch bound
above did not count them. `branch.renumber_migrations` then answered
`head_changed`, and `pull_request.await_checks` waited on #442, which could
never match.

Now the host checks the task's recorded pull request on the forge when it
accepts `branch.publish`. A pull request that is merged or closed and is at
neither the result head nor a refresh AQ recorded for it is **retired**:

- The frozen request names no pull request. It leases on the head the forge
  branch is at now (or creates the branch when the forge deleted it), and it
  records `retired_pull_request`. The push replaces the branch under that exact
  lease. The old pull request's commits are already merged or abandoned.
- `pull_request.open` freezes `retired_pull_requests` and does not reuse those
  numbers. It finds an open pull request of the branch or opens a new one. The
  new pull request replaces the task's `delivery_pull_requests` row, and later
  checks and merges use it.
- If either forge read fails, the request is frozen as before, and a later
  acceptance tries again.

Repeated identical refusals before dispatch are bounded. When one exact
result's `branch.publish` has been refused before dispatch with the same reason
Settings `delivery-limits.publication_refusal_limit` times since its last
`result.publication.redispatch`, the host records the delivery hold
`publication_refused`. That stops the result's announcements and so its
delivery events, and the hold reaches the project supervisor. The supervisor's
task read names the latest refused operation, the reason, the frozen pull
request and lease, and the count and window. `result.publication.show` lists
every publication operation of the result (`diagnostic:
publication_not_dispatched`, `reason`) and its `delivery_decision`.

Recovery is `result.publication.redispatch` on the result. It lifts a
`publication_refused` hold as it lifts `publication_stuck`, and queues the
first publication again. That publication is frozen afresh, so it retires the
finished pull request as above. `result.publication.redispatch` takes no
branch name: delivery always publishes to the task branch `aq/<task>` and opens
a new pull request for it, so a fresh branch name is not needed.

## A new result while the pull request is in the merge queue

Task 36719f1d (live 2026-12-25, task ab649eb5, PR #1142): the merge queue held
the pull request at head 618ed1b8 when the task's next result (c75c398d) was
ready. GitHub refuses every push to a queued pull request's branch, so five
publications under lease 618ed1b8 were refused as `remote_rejected` /
`unreachable`, and the queue kept testing the stale head until the global
supervisor ran `pull_request.dequeue`.

Before it dispatches `branch.publish` for a result whose task has a pull
request, the host reads that pull request and its merge queue entry:

- **Queued at the head AQ last published for the task** (the lease), or the
  owner or a supervisor requested this publication with
  `result.publication.redispatch`: the new result supersedes the queued head.
  Delivery dequeues it, records the withdrawal (`delivery_queue_withdrawals`,
  reason `superseded_by_new_result`, a task comment and the
  `aq_merge_gate_withdrawal` readiness reason) and publishes on its next pass.
  The new head goes through the normal checks and merge, which enqueue it
  again. An AQ withdrawal is not an owner or supervisor dequeue: it fences no
  head and needs no `task.retry` with enqueue.
- **Queued at any other head**, or GitHub refused AQ's dequeue: no push is
  sent. The result is held `pr_branch_in_merge_queue`. The hold's detail names
  the pull request, the queued head and the new head. The hold reaches the
  project supervisor and then the global supervisor. AQ asks GitHub again on its
  delivery interval and publishes by itself once the pull request leaves the
  queue. A supervisor can run `pull_request.dequeue` for the pull request, or
  `result.publication.redispatch` for the result, which lets delivery dequeue
  the stale head and publish.

If the forge cannot be read, the push is sent as before. A push the remote
refuses keeps its `remote_rejected` answer note and records a bounded
`rejection_class` on the operation, which `result.publication.show` returns:
aq-git's class when it reports one (`non_fast_forward`, `stale_lease`,
`hook_declined`, `protected_branch`, `permission`), `merge_queue_locked` when
the forge shows the pull request queued at another head (the result is then
held `pr_branch_in_merge_queue` as above), otherwise `unclassified`. Any other
value is `unknown`. Raw remote text is never recorded.

## Open a fresh PR for an already published result

The owner, global supervisor, or supervisor of the named project can run
`result.pull_request.open` when the task's recorded PR merged or closed at
another head and the retained result is already on its forge task branch:

```sh
aq run result.pull_request.open \
  --param project_id="$project" --param report_id="$report" \
  --param revision="$revision" --param repository_id="$repository" \
  --param operation_id="$operation" --json
```

This command opens against the project's default branch, records the new PR
number on the task, and clears only the `pull_request_closed` delivery hold.
Ordinary delivery then resumes checks, merge queue admission and settlement.
It never pushes or changes the retained head. Project supervisors can name
only their own project; workers have no route.

The receipt reports `state: refused` with `result_head_already_on_target`
when the exact result is already an ancestor of the current target, or
`open_pull_request_exists` when the branch already has an open PR (including
one against another base). A task branch at another head is refused as
`task_branch_head_differs_from_retained_result`. Inspect or settle an
already delivered result through the existing delivery recovery commands.
Replay the same operation ID and request for the same receipt, including
refusals. If interrupted while creating the PR, replay that operation to
recover its opening; another operation is refused as
`pull_request_opening_pending` until the original finishes.

### Delivery opens it by itself after a closed pull request

Task 706e4c5a (live: aq-worker task efdb55e6): AQ closed PR #404 when the
task restarted, the restarted attempt republished the task branch, and no pull
request was opened for it. Delivery held the result as `pull_request_closed`
until the global supervisor ran `result.pull_request.open` (#406).

Now delivery recovers this itself. On every delivery pass
(`collect_result_ready`), the host looks for results held `pull_request_closed`
that are still their task's current result. For each one, it runs the same
opening as `result.pull_request.open`, with these differences:

- The operation ID is fixed for the result and the recorded PR number, and the
  actor is delivery's own fixed actor. The receipt's request carries
  `"automatic": true`. Every later pass or replay of the same decision reuses
  that operation. A crash between the forge create and the database receipt is
  recovered on the next pass by finding the open PR, so a replay never opens a
  second PR.
- A recorded PR that merged is refused as `recorded_pull_request_merged`.
  Recovering a merged PR needs the manual command.
- Delivery opens a PR only when the recorded PR closed without merging and
  the task branch is at the exact retained head, which means it was
  republished. All of the manual command's refusals still apply:
  `result_head_already_on_target`, `open_pull_request_exists`,
  `task_branch_head_differs_from_retained_result`, `result_not_published`
  and `pull_request_opening_pending`.

When the PR opens, delivery records its number on the task, clears the
`pull_request_closed` hold and logs `delivery opened a fresh pull request for
a closed one` under `aq_delivery_dispatch`. The next announcement of the
result goes on to checks, merge queue admission and settlement. A refusal is
recorded once as that operation's receipt and is not retried. The hold and the
supervisor notification stay as before, and `result.pull_request.open` with a
fresh `operation_id` remains the manual recovery.

## Record a pull request merged outside delivery

Migration 0228 (task d5ea8d9f). A supervisor or operator sometimes restores
the exact retained commit to its task branch `aq/<task>` and opens the pull
request after the original dispatch was lost. GitHub merges it, but AQ holds
no publication, pull request or merge for the result: the task waits as
`result_ready` with no linked pull request and its dependents wait with it.
Observed on protected `main`: aq-git PR 32 (merge `42c80caf`, task
`95e78df1`) and aq-playbooks PR 22 (merge `20d1d2b7`, task `2772df03`).

An owner or the result's project supervisor records the merge:

```sh
aq run result.delivery.merged \
  --param project_id=PROJECT --param repository_id=REPOSITORY \
  --param report_id=RESULT --param revision=REVISION \
  --param attempt_id=ATTEMPT --param assignment_generation=GENERATION \
  --param pull_request=32 --param operation_id=$(uuidgen) --json
```

AQ reads the forge and the onboarded default branch's protection. Omit
`pull_request` to find the merged pull request from `aq/<task>`. Supply its
number to identify a merge from another branch in the same repository
(for example, `recover/<task>`). All of these conditions apply:

- the exact current result of a stopped Git-granted attempt that still holds
  its task, at the named attempt and assignment generation, with no
  completion or return decided on it, under the actor and settlement fences;
- the project's current delivery target is the result's repository and
  binding generation;
- the base is protected (classic protection or an active ruleset)
  (`base_not_protected`), the pull request merged into it
  (`wrong_target`, `no_merged_pull_request`) and
  GitHub reports its merge commit (`no_merge_commit`);
- for the task branch, the merged head is the exact retained commit. If the
  branch was updated with main, central aq-git verifies that the merge is on
  synced main (`merge_not_in_synced_main`), the merged head contains the
  retained commit (`retained_head_not_merged`) and the retained change
  survived the update (`delivered_change_reverted`, `delivery_unverifiable`);
- for a named pull request from another branch, central aq-git proves that
  its head and merge commit both contain the exact retained commit and that
  its merge commit is on synced main. The receipt records the named pull
  request and its merge SHA with `fit: alternate_branch`.

A verified merge is recorded once per result: the same
`delivery_merge_evidence` the playbook's own merge records (with the retained
head as its expected head), the task's merged pull request for `work.read`,
and an immutable receipt in `delivery_external_merges`. The same transaction
schedules one replay of the original result. A `publication_stuck` hold on the
result ends, as a redispatch ends it. Other holds stay with their owners.

The response includes `replay.state`. A `queued` replay waits for the delivery
driver. An `announced` replay has a durable `event_id` for
`aq.work.result_ready`. `held` identifies a pending review or admission hold.
`completed` or `inactive` identifies a result that no longer needs delivery.

An exact verified merge needs no further attempt or return. It also settles a
result whose lineage used up its retry or return budget
(`returns_exhausted`, `lineage_retry_budget_exhausted` and the other lineage
budget holds) while its stopped attempt still holds the task. The settlement
passes the gates of `work.complete`, releases the claim, completes the task
and clears the budget hold. It needs no `task.retry`, delivery return or
`attempt.abandon`. Scope, quarantine, question and pause holds still gate it.
A merge at another head never settles the result. Delivery reconciliation
reports the merged head and the retained head once.

For an older receipt with no replay, repeat the exact
`result.delivery.merged` command. AQ returns the first receipt and schedules at
most one replay for the still-current result. A fresh operation ID also returns
that receipt. If the event exists and the outbox lists it as held, retry that
event with `playbook.event.retry`.

Delivery uses the recorded merge to answer `branch.publish`,
`pull_request.open`, `pull_request.await_checks` and `pull_request.merge` at the
project's current delivery target. The replay issues no forge writes, and an
audited dequeue still fences any actual enqueue. The playbook makes its own
decisions and uses `work.complete` to finish the task in Graph, release the
claim and ready its dependents. A squash or rebase merge of an updated branch
can still require an owner decision (`delivery_unverifiable`).

### Review later edits that overlap the result's own hunks

Task d864d725. The survival check stays strict: when the updated task branch
edited the retained result's own lines again (for example conflict
resolutions while updating with main), `result.delivery.merged` refuses with
`delivery_unverifiable`. When every such path is a text edit, the refusal
lists them under `overlapping_paths`. Observed: aq-server PR 1039 (task
`add07564`) with four delivered files.

A supervisor reads each listed path on the latest synced main and repeats
the command with a `review`:

```json
"review": {
  "synced_main": "<latest synced main SHA>",
  "paths": {
    "<each listed path>": {"verdict": "survives",
      "evidence": "what you read on main, with the merged pull request link"}
  }
}
```

AQ repeats the forge, lineage and survival checks. It records the merge as
`fit: updated` only when the review names exactly the paths it refused,
each for an overlapping text edit, and `synced_main` is the latest synced
head. The receipt's `merged.patches.review` records the reviewer, the synced
main head, the pull request URL and each path with its verdict, evidence and
the reason the check refused it. Settlement then proceeds as for any
verified update. Refusals:

- `review_verdict_missing`: a refused path has no verdict;
- `review_path_not_refused`: a reviewed path was not refused;
- `review_main_stale`: `synced_main` is not the latest synced main head;
- `delivered_change_reverted`: a path, or the result's text on it, is back
  at its exact pre-change state;
- `delivery_unverifiable`: any other ambiguity, such as a deleted or moved
  file, or an unreadable patch;
- `review_not_required`: the merge is proven without a review (the exact
  retained head, an alternate branch, or a change that survived);
- every lineage refusal (`merge_not_in_synced_main`,
  `retained_head_not_merged` and the others above) is unchanged.

## The exact held head merged outside AQ

A verified external receipt for the same PR, retained head and delivery
target can end an obsolete queue wait. AQ must have stopped before dispatch
and the original root run must already be finishing with only its merge
answer outstanding. AQ records `not_mergeable` with diagnostic
`obsolete_merge_wait` for that operation. The result, claim, external
receipt and admission hold remain intact. The replay waits for review.

Use `task.delivery.show` with the project and task IDs. Check the hold's
release condition against the actual merged revision and the external
receipt. If the condition is satisfied, an owner or authorized supervisor
can call `task.delivery.release` with the project and task IDs, `hold_id`,
a fresh `operation_id`, supporting `evidence` and the exact `result_id`,
`pull_request` and `published_head` from `current_revision`. A missing or
different head requires investigation. After all required approvals and
the original run's completion, the replay uses the receipt without another
forge write. If the evidence does not satisfy the condition, keep the hold.

A queue hold recorded before publication, or one with an older merge wait
still running, shows no pull request or head in `current_revision` after the
merge. Its release can still name the receipt's exact `pull_request` and
`published_head`, or omit both to take them from the exact
`aq.external-merge.v1` receipt. Any other pull request or head is refused.
Once every hold is released for that tuple, delivery reconciliation settles
the result from the recorded merge through the normal gates. A merge wait for
the same pull request and head then answers `merged`.

When a corrected result publishes to the same task branch and its existing
open PR, `current_revision` binds the new result's publication head to that
PR immediately. Approve that exact tuple with `task.delivery.release`;
an approval for the previous result or head does not carry over.

To cancel the hold permanently, its recorded owner or a global supervisor
can call `task.delivery.withdraw` with `project_id`, `task_id`, `hold_id`,
a fresh `operation_id` and a non-empty `reason`. Repeat the same request to
recover the receipt. `task.delivery.show` retains the hold and its withdrawal
reason, actor and timestamp, with `active: false`. Withdrawal applies to
future revisions too; other holds still require their own approval or withdrawal.

## An amended pull request merged while queue approval was pending

For a queue hold that stopped AQ before dispatch, AQ checks the numbered
pull request at most once every five minutes. If the same task branch merged
into the configured default branch at a different head, AQ ends the obsolete
merge wait with `not_mergeable` and diagnostic `obsolete_merge_wait`.
The original result stays on an owner-gated `policy` hold. The task claim and
the queue hold remain in place. No approval or delivery receipt is issued.

Read `task.delivery.show` and the recorded decision before reviewing the
changed head with `result.delivery.correction.show`. Verify the review
conditions and CI on the exact amended revision and synced main. Only an
explicit, authorized review can accept the correction. A merge elsewhere
does not prove that the conditions on the old revision were satisfied.

## A retry whose recorded checks predate main

Task d5ee42e1 (task 2730928f, PR #1027, result a8412dd4): the result failed
only the LFS custody smoke test on 23 December. Main fixed that test later,
but `task.retry` only reran delivery, and the rerun's check wait read the
same failed checks of the same head again. Without manual Git work, the
result could never be delivered.

`task.retry` on a held result still starts no agent. It now also records the
retry on the hold (`delivery_decisions.retried_at_ms`, migration 0387). While
the result stays held, the host freezes `refresh.retried` into each of its
check waits (`with_refresh`). The wait
(`aq_delivery::commands::Delivery::await_checks_step`) decides as follows when
GitHub reports the required checks **failed** on an open pull request at the
retained head, or at a head AQ recorded as its refresh:

- **The head lacks the protected target's current head.** GitHub's comparison
  of the base head with the pull request head is `behind_by > 0`, so the
  checks ran before main moved. The wait does not answer `failed`. It asks
  GitHub to update the branch (`update-branch` with `expected_head_sha`).
  This uses the same branch refresh, refresh slot and record
  (`delivery_branch_refreshes`) as a green pull request that is behind main.
  GitHub merges main into the task branch as a new commit. Nothing is
  force-pushed, and the retained commit is not rewritten. The wait accepts the
  new head only when its parents are exactly the retained head and the base
  head, then waits for the required checks on that exact head. Green checks
  answer `passed`, and the merge is pinned to that head (`pull_request_head`).
  It goes through the merge queue and settlement like any green result.
  Failed checks answer `failed`. The hold's evidence in `task.work` and in
  the supervisor's hold notice names the merged head, main's head and the
  failed checks. A head that falls behind again is
  refreshed from itself, at most once for each pair of head and base.
- **The head already contains main's head** (no change on the target since).
  The checks are current, and the wait answers them as before.
- **No retry recorded**, or GitHub's comparison fails with a definite error.
  The checks decide as before. A transient read error decides nothing, and
  the wait looks again.

AQ does not resolve a content conflict. When GitHub refuses the branch
update, the wait answers `conflict` and records the diagnostic
`stale_checks_conflict`. A scratch `git merge-tree` of the two commits,
read-only, lists the conflicting paths. The diagnostic's detail names main's
head, the retained head, the failed checks and the paths (at most 50). The
delivery document's existing conflict path then returns the task to its
agent on the same task (`work.return` with `merge_conflict` and
`update_from_main`). The return posts a system task comment
(`aq.stale-checks-conflict/<result>`) with the same text. The next attempt
starts from the retained task branch and merges main itself. The original
result keeps its retained commit, publication and pull request. The task
branch stays at the retained head.

To check the state, read `task.work` for the held result. `delivery_branch_refreshes` holds the refresh for the retained head:
`from_head` is the retained head, `base_head` is main and `merged_head` is
the new head. The check wait's `answer_note` carries any
`stale_checks_conflict` detail.

## A held result after task.retry released its attempt

`task.retry` can release the attempt whose result a delivery hold names. The
result stays retained, but it is no longer the task's current revision:
`task.delivery.show` reports `current_revision` without a result and adds
`retained_result` to each hold, with the result and attempt IDs and a
`state`. `released` means no newer attempt started, and `superseded` means
one did. `settled_not_deliverable` means this hold settled it.

Delivery acts only on the attempt that holds the task. To deliver the
result anyway, call `task.delivery.release` for that hold with the retained
`result_id` and its exact pull request and published head, as for a current
result. While the result is `released`, the release first gives the task
claim back to the released attempt and then records the approval, in one
transaction. Delivery then continues from the hold as before the retry, and
the scheduler does not release the attempt again for that retry. The response
and the hold in `task.delivery.show` carry `custody_reclaimed` with the
attempt and its released `claim_revision`. A later `task.retry` can release
the attempt again. The release is refused, and nothing changes, with:

- `delivery_result_superseded` once a newer attempt started;
- `delivery_result_successor_offered` while another attempt (an offer made
  after the retry) holds the task;
- `delivery_result_not_held` when the hold did not name the result when it
  was recorded, or was withdrawn;
- `delivery_result_already_settled` after the result was settled.

`task.needs.set` refuses with `needs_blocked_by_retained_delivery` and names
the hold and the result. To drop the result, an owner or authorized
supervisor calls `task.delivery.settle` with the project and task IDs,
`hold_id`, the retained `result_id`, a fresh `operation_id` and `evidence`.
The same operation ID returns the saved settlement. A second settlement of
the same hold and result is refused with `delivery_result_already_settled`.
Settling changes no branch, pull request or retained source, so the result's
branch stays in custody for review.

### The integration attempt after a binding generation change

An integration attempt that `task.retry` (`source_conflict=true` or an owner
reason) released for a held result starts from the predecessor's retained
export, and its Git grant leases the task branch, so it resumes from the
retained task branch head. That export pins the repository binding generation
it was taken under, and its retention handle belongs to that generation. A
`project.binding.refs.add` or any other binding update raises the generation.
The replacement then observes the followed ref's retained main sync, as a
first offer does, and still leases the task branch (task b56041f3, 27ccd63b).
Before this change it read the remote's current head and checked it against
the project policy's own retention handle, which held neither. Every poll was
refused with `source_retained_object_mismatch` at `initial source read`,
until `replacement_successor_stuck`.

A retained source that is still refused names the exact object. The
`source_observation` reason in `task.work` carries
`retained_source`: the predecessor, the `commit`, the `retention_handle` that
should hold it, the `recovery_handle` AQ retains it again under, and the
`task_ref`. Its message names the recovery. When central aq-git no longer
holds the handle, AQ retains the commit again by itself, from central aq-git
or after one fetch of the task branch. A handle that still holds another
commit is never overwritten. Compare it with `source.exports.show`. A
`replacement_successor_stuck` comment repeats the same text. `task.retry
fresh=true` is the exit only when the commit is in neither place
(`replacement_retained_source_unrecoverable`).

## Review overlapping edits on fast-forward main

Use `result.delivery.overlap.show` for the exact report ID and revision of a
stopped, successful Git-granted attempt, with its project and repository IDs.
The project must fast-forward its onboarded default branch. AQ verifies
that synced main descends from the original retained head and that the forge's
required CI passed on that exact current commit. The response includes both
full-index patches, their commit ranges and digests, the exact overlapping
paths, the pinned acceptance criteria and a review digest.

Review the original change and later edits together and test the behavior on
the named main commit. Call `result.delivery.overlap.accept` with the same
identity, a fresh `operation_id` and the returned `review_digest`. Supply
`acceptance` keyed by criterion ID, `reviewed_paths` keyed by the exact paths
in the response and `commands` with the behavior test commands and their exit
codes. Record how each criterion is fulfilled and how the later edits preserve
the behavior on each overlapping path. A publication in progress or a
required owner checkpoint holds the result.

Use `result.delivery.overlap.show` to inspect the immutable review and the
settlement disposition. A confirmed disposition includes the Graph receipt
for the original result's task. If Graph's answer is pending, the existing
settlement owner checks the original request's receipt before any repeat.
Repeating the same acceptance request preserves the review and Graph
operation identity.

## Decide an independently delivered task whose stopped attempt still holds it

Use this when a stopped attempt, often a failed one, still holds its task,
the work was recovered and merged through another change, and the original
attempt cannot certify success (task 98fd1031). Call
`result.delivery.independent.show` with the exact report ID and revision of
the attempt's current report. It names the attempt, its assignment
generation, the current task version, the latest synced protected main, the
pinned acceptance criteria and whether the attempt's effects are reconciled.
It refuses a live attempt, another holder, an owner hold, a pending owner
decision or retry, a checkpoint, a publication in progress and a result that
already has another delivery or settlement.

Run CI on exactly the named main commit, and judge every criterion against
the current task. Then call `result.delivery.independent.accept` with those
identities, a fresh `operation_id`, `published_head` (the synced main),
`delivered_base` and `delivered_head` (the delivered change, which must be in
main's history and not reverted by later edits), the passing `commands`,
`acceptance` keyed by criterion ID and a `reason`. AQ also verifies required
checks on that exact commit through GitHub branch protection or an authenticated
host CI watcher for an AQ-managed repository. A supervisor cannot decide a
task whose policy requires the owner's review. AQ confirms the original
source retention and reconciles the attempt's effects before recording a decision.

If later text edits overlap the delivered change, the refusal lists the
reviewable paths. Compare each edit with the criteria on the named main.
If the work survives, repeat the independent acceptance with a fresh operation
ID and `reviewed_paths` mapping each listed path to the evidence. Keep the
actual delivery range. AQ records both patch hashes and the path evidence.
Reverts, removed files and unreadable changes cannot use this review.

### Accept a finished no-change workspace verification

A successful verifier with a read-share checkout can finish without a source
change or a retained delivery head. Use `result.delivery.independent.show`.
When `basis.no_change` is present, AQ has a complete workspace plan with no
changed source, including Home against the task's original lineage base.
Call `result.delivery.independent.accept` with `no_change: true`, and set
both `delivered_base` and `delivered_head` to the shown `published_head`.
Supply the usual exact attempt and task identities, passing CI commands,
criterion evidence and reason. The owning project's supervisor can make this
decision unless the task requires human owner review.

AQ records `accepted_no_change`, the unchanged checkout set, the original
result and the acceptance evidence with the guarded task completion. The
claim is released only after Graph confirms completion. No abandonment or
separate `task.complete` is needed. A changed Home, changed writable sibling,
missing input, pending owner decision or failed report cannot use this mode.
The existing delivery routes still require target acceptance for changes.

### A repair pull request merged the change after the task changed

This route also settles a successful result whose own pull request never
merged, when a repair pull request carried the change with rewritten commits
(for example a migration renumbering). `result.delivery.merged` then refuses
with `retained_head_not_merged` and `result.delivery.correction.show` finds no
merged pull request that carries the retained commit. Both refusals name this
route. Use the repair pull request's range as `delivered_base` and
`delivered_head`; AQ checks the delivered change itself, not the retained
commit.

If the task's title, body, acceptance criteria or dependencies changed since
the attempt was pinned, `result.delivery.independent.show` returns
`acceptance_basis` (`repinned_to_current_task_version`). It names the pinned
and the current task revision, and `acceptance_criteria` and `task_version`
are then the current task's. Judge the delivered work against those current
criteria and add a `repin_reason` to the acceptance. AQ records the re-pin,
the pinned criteria and the reason in the decision receipt. The Graph
completion expects exactly the current version, so a later edit refuses it
and you must read the show again. Without a `repin_reason`, acceptance is
refused with the changed versions, and `repin_reason` is refused when the
basis did not change. A metadata-only edit (priority, route, labels) is not a
re-pin.

The accepted decision records the attempt's disposition
(`superseded_by_independent_delivery`) together with the task's guarded Graph
completion. The attempt keeps its claim until the Graph receipt releases it,
so no replacement starts in between, and dependents then wait only for the
delivered head in their base. The original report, its outcome and its
source are kept unchanged. Repeating the same request replays the decision.
The completion sweep and the playbook drive a pending completion with the
same payload.

## Evidence and release prerequisites

The source-only sandbox authenticated the exact result/retained commit above;
the report still had empty `source_receipt_ids`. The deployed supervisor-host
read of operation `dfd8cb53` returned `not_found`. The sandbox did not have a
supported private-journal bridge, so it could not determine the original remote
rejection class, confirm runtime capability, or prove publication acceptance.
No live reconciliation was run. Cross-project supervisor coordination was
refused by the scoped mailbox; the protocol/evidence request was forwarded to
the global supervisor. Later mailbox reads became unauthenticated, which is
not authority to change credentials.

Before release, the operator must approve the reviewed server change/migration
and verify access to the original private socket and its runtime capability.
The repair migration is now 0189 after the supplied tree introduced another
0185 and migrations through 0188. Recheck that numbering
against current main before release; this sandbox has no Git history.
Before using recovery, obtain a separate decision for the exact original
operation and result. Any remote-policy correction or later publication retry
requires its own explicit decision. Existing source leases and review gates
remain prerequisites; a successful source test is not deployment evidence.

The repair's earlier failed-check input is separately bound by a supported
`result.review.show` read: report
`4424f991-19cd-4502-95e9-91b50cd20bf0` at revision
`d9fac451948dfaf937b2f5300051cf2b47c3fc20ec18ab67d3812b20ac10b0ec`,
recorded source head `489acd898966ce1d9b07a61b753748ed55779e32`.
The supported result-read response supplies provenance, without check-job or
assertion fields. A CI/operator read of that revision's bound required-check
failure is still needed; PostgreSQL teardown logs do not identify the failure.
This read does not inspect either original publisher journal or establish
publication acceptance.

The [source validation record](../implementation/retained-publication-recovery-validation.md) lists the exact code fingerprint, commands, outcomes and unrun checks.

## Owner commits on a delivery branch (2026-12-08)

Check waits with a frozen delivery target verify descendant PR heads and read
checks on the verified head. Older waits without that target now report
`pull_request_head_changed` immediately when the head differs, with instructions
to retry delivery with a frozen target or reconcile the branch. They do not
keep silently waiting for checks on the retained commit.

A `publish_conflict` hold can also rejoin delivery using an external merge
already recorded by `result.delivery.merged`. The recovery sweep checks the
receipt against the current project, task, attempt, result, retained head and
delivery target. It then announces the result again; the playbook replays the
recorded merge and retains its normal completion and review gates. No new push
or publication lease is needed, even if the merged branch was deleted.

After deploying this fix, inspect task `9a960ace` and its result `3909cded`:
the existing external merge receipt should wake its publication hold on the
next delivery recovery sweep. Confirm the new delivery run completes and the
attempt releases its task. For `ea547fd5` / result `449124eb`, inspect the current
task and attempt first: the task thread reports manual completion and abandonment.
An already released attempt needs no replay. If a live check wait remains, expect
current-head check observation or the explicit head-change hold described above.
Deployment and these live release checks require operator verification; this
source change does not perform them.
