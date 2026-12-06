# Inspect and recover an exact retained-result publication

This procedure preserves the worker's result and every original publication
identity. It does not authorize a live reconciliation, a retry, a permission
change, acceptance, release, merge or deployment. An operator must separately
authorize use of the recovery command after ordinary review and release checks.
No command in this procedure sends `publish` or `operation.resolve`.

The commands are available in every server build. An owner,
or a supervisor with the existing owner bridge (`supervisor_full_access`), may
inspect/reconcile. A project supervisor is restricted to its own project path.
Agent grants are unchanged. The configured `source_retention.git_socket` must
reach the **original** aq-git installation; a supervisor-host `operation.show`
is a different journal. Its `not_found` says nothing about the push.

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

Migration 0189 records immutable dispatch fences, frozen recovery requests and
receipts. It fences existing publication intents before the upgraded driver runs.
New dispatches are reserved only after read-only PR preflight succeeds. Historical refusals remain intact. New publication UUIDs cannot evade
the exact-result dispatch fence. A recovered receipt can re-enter the existing
result-ready/delivery path, where ordinary checks, review and settlement gates
still apply. Recovery does not change source retention, report bytes, budgets,
dependencies, holds or human decisions. There is no forced-publication or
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
- **Authorized.** An owner or the global supervisor ran
  `result.publication.redispatch` (project supervisors are refused):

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

## Announce a result whose publication was never dispatched

Migration 0220 covers the case where `result.publication.show` lists **no**
operation for a `result_ready` result (live 2026-12-06: aq-worker result
`ef88c769`, zero operations after 90 minutes; four aq-server results the same).
Nothing was dispatched, so `reconcile` (which needs a
`publication_operation_id`) cannot help. Two emitter defects could cause it:

- The result's last `aq.work.result_ready` counted as outstanding while any run
  of it was not in the engine's run history, with no bound. A run lost across
  a server restart before it requested the publication therefore held the
  result back for good. Such a run now holds it back only within Settings
  `longest_check_wait_ms` + `decision_repeat_ms` of the announcement (62
  minutes by default). Once a run has requested the result's `branch.publish`,
  the result still waits for that run.
- One result whose Graph task could not be read (or whose event could not be
  built) rolled back the whole announcement pass, every pass, so that no
  result of the namespace was announced. It is now skipped (looked at again
  behind the others), and the pass reports `announcing results` in the driver's
  reason.

To announce such a result at once, an owner or the global supervisor runs the
same `result.publication.redispatch`. For a result with no dispatch, it resets
the result's announcement state, so the next delivery pass sends
`aq.work.result_ready` and the playbook run dispatches the first publication.
It pushes nothing itself and refuses a result with a delivery decision. The
receipt has `state: announce_requested`, `publication_operation_id: null` and
`previous_announcement` (the emission it replaced, as evidence of why the
result waited). Repeating the operation ID returns the same receipt. For
`ef88c769` (use the aq-worker project's ID, as in `result.publication.show`):

```sh
aq run result.publication.redispatch \
  --param project_id=AQ_WORKER_PROJECT \
  --param repository_id=05bc6a33-1f3f-5e71-97ba-56c855715cb5 \
  --param report_id=ef88c769-9f9d-4c55-ab5a-d667a2839088 \
  --param revision=c2053a658b5d823b28463cc0f2ece5577b0cfef50e55aae291c6bb67f63de0b8 \
  --param operation_id=$(uuidgen) --json
```

Then `result.publication.show` lists the new `branch.publish` operation after
the next delivery pass. If it still lists none, the driver's reason for
`announcing results` names what fails.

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
