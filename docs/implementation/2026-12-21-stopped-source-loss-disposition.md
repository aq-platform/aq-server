# Guarded disposition for stopped attempts whose source may be lost (2026-12-21)

Task `9aca3408`, requested by aq-worker task `01677484` for aq-git attempt
`a8176501-6d34-5b01-acf4-042aae5766dd`.

## Case

`attempt.abandon` records a reason and the stop, ends the lineage and lets a
fresh attempt start. It does not check whether the attempt's source still
exists anywhere, and it does not reconcile effects. `source_unavailable` covers
only attempts that reported a result: a cancellation or a platform
interruption past its source deadline. A stopped attempt with no result
report, whose worker has lost the source, had no guarded way out.

## Change

The worker reports local custody first, and the owner then records the
disposition.

**`POST /v1/worker/profiled/source-custody`** (`profiled_execution::source_custody`)

The enrolled worker states, with its node credential, whether it still holds
any local copy of the source for one of its own stopped attempts
(`local_custody: absent | present`). The report names:

- the attempt ID;
- the original assignment generation;
- the hex digest of the recorded stop receipt;
- the node's current boot.

The server refuses any other node's attempt, a stale boot, a different
assignment generation, an attempt with no stop or a different stop, and a
worker clock that is ahead of the server. Each refusal has a typed
`source_custody_*` code. A report is recorded once per node operation, in
`profiled_stopped_source_custody` (migration 0338, immutable), and an exact
retry replays it.

**`attempt.dispose_source_loss`** (`POST /api/execution/attempts/{id}/source-loss-disposition`, owner)

The request carries `operation_id`, `assignment_generation`,
`stop_receipt_digest` and `reason`. The server takes the same
node -> attempt/hot locks and operation key as abandonment, then checks these
conditions in a fixed order. Each failure has a typed `source_loss_*` code.

1. Replay. An exact retry returns the recorded receipt. Any other request for
   a disposed attempt is refused, and so is a reused operation ID.
2. The attempt is held and stopped, and its hot stop is its recorded Stopped
   receipt. It has no result report. It has no accepted, prepared or confirmed
   settlement, no completion and no indeterminate delivery.
3. The assignment generation and the stop receipt digest match the request.
4. Material takes precedence over loss. The server refuses when any of these
   holds:
   - the worker's newest report says `present`;
   - a source transfer is still in flight (`import_pending`, or an upload that
     is recent or dispatched);
   - the attempt already has retained source;
   - a transfer was retained or a checkpoint was confirmed;
   - the aq-git task branch has moved from its lease.

   An aq-git branch that cannot be read refuses as `central_custody_unverified`.
5. The worker's newest report says `absent` and is at most one hour old.
6. Effects are reconciled independently of the source checks, from the
   attempt's own ledger, with the same reader as `stopped_settlement`. Every
   operation must be final. An operation that is in flight, unknown or
   inconsistent refuses as `effects_unresolved`.

On success, exactly one receipt is written to `profiled_stopped_dispositions`,
in the same transaction that releases the claim. It is therefore recorded
before any fresh admission, and lineage handling is the same as for
abandonment. The receipt's `source_loss` field holds the evidence:

- the assignment generation;
- the worker's absence report (node, boot, operation, request digest and times);
- the central-custody finding (`not_git_granted`, or `task_branch_at_lease`
  with the ref and head);
- the reconciled effects receipt.

The stored disposition value stays `abandoned`, because the table's CHECK
constraint and guard require it. The `source_loss` field tells the two kinds
apart. `attempt.abandon` never replays a source-loss receipt as its own.

Nothing else changes:

- the stop receipt, the attempt's hot and offer state, its launch binding
  and its execution spec;
- the agent launch binding. The stop already revoked the agent credential,
  so the disposition closes it only if it is somehow still live;
- retained material: none is deleted.

## Tests

`it_profiled stopped_source_loss::` covers:

- the material-absent path, including one receipt, the released claim,
  unchanged original records, replay and conflicting retries;
- material-present precedence for local custody, a transfer in flight, a
  retained transfer and retained source;
- missing and stale absence reports;
- assignment and stop mismatches;
- unresolved effects;
- the worker route: authentication, ownership, boot, assignment, stop and
  operation replay or conflict.

## Not covered here

The worker side is aq-worker behaviour, in a separate repository: it inspects
its local state and sends the report. Fixtures exercise the server boundary
with the worker's node credential. They do not run a worker sandbox or a live
aq-git service. A moved task branch is covered by the shared
`stopped_settlement::read_branch` reader, not by a dedicated test here.
