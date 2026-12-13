# Observation quarantine and recovery

Use this when a worker holds signed observation records that the server
cannot admit when they arrive, because the node has **no enrollment** for
their source, or the source was **released and its final drain is over**.
It covers what the server does with such records, which of them durable
evidence can still account for, and how an operator previews, applies and
reconciles the change on a real host.

This is an **operator** procedure. The preflight and the report are
read-only. Recovery writes ledger rows; it never moves a node's sequence
cursor, enrolls a source, or changes an attempt.

## Why records were lost before

The batch route (`POST /v1/worker/observations/batch`) enrolls each attempt's
catalog source and then ingests the batch. Enrollment needs a live attempt, so
an attempt that ended before its first batch arrived is never enrolled.
Ingest refuses a source it cannot find (`for_ingest`) as `unknown_source`:
both a source without an enrollment row and a released source whose
`accept_until_ms` has passed. A refusal refuses the source, not the batch: the
receipt still acknowledges the whole sequence range so that one source cannot
stall the node. The worker then deletes every record the receipt covers, so a
refused record's only copy was gone.

## What the server does now (migration 0280)

Ingest still refuses both classes as `unknown_source`, with the same reply
bytes, and still advances the node's cursor. In the same transaction that
writes the receipt, before the receipt can acknowledge anything, it keeps each
record of such a source byte for byte in `observation_quarantine` (node,
sequence, event, message, claimed source, generation and attempt, class
`missing_enrollment` or `expired_drain`, time). The bytes are charged to the
node's retained-bytes limit like admitted records; if the limit is reached the
whole batch is refused and the worker keeps every record. Nothing in the
quarantine counts as observed or accounted.

What did not change:

- **Expiry.** A record of a source whose final drain is over is still refused
  and never admitted by ingest. Only an explicit recovery can admit it, and
  only on proof.
- **Refusals.** A source refused for binding, provenance, parser or control
  shape, and every later record of a source with a standing refusal, is
  refused and not quarantined.
- **Replay.** An exact replay of a packet returns its stored receipt and keeps
  nothing twice; a re-send of acknowledged records under a new message is a
  sequence conflict and changes nothing.

Row retention never collects a packet while one of its quarantined records is
not recovered. The tables are append-only.

## Which evidence suffices

Recovery (`observations::quarantine::authenticate`) authenticates a record's
source from durable server evidence only, never from the record's own claims.
Every record must pass all of these:

- it is a valid sealed record (its body digest matches) of a session on the
  node that delivered it;
- its attempt was not retired by row retention, and the attempt's retained
  authority (a granted profiled attempt, terminal history allowed) confirms the
  record's binding: project, task, lineage, attempt, generation and session;
- its source is authenticated as below;
- it passes the checks ingest applies to an enrolled source: the source's
  binding, native session key, a parser the source's catalog entry lists, and
  the control-record shape;
- no ledger event holds its sequence or event ID.

| Class | Evidence | Outcome |
| --- | --- | --- |
| Expired final drain | The node's stored enrollment (`observation_sources.authority`, digest-checked), with no standing refusal. | Recoverable, `enrolled_authority`. |
| Missing enrollment for the launch generation, catalog unchanged | The retained offer pins the entry. The resolved selection and the trusted accounting catalog reproduce that entry and the exact source ID for the attempt at generation 1. | Recoverable, `catalog_derivation`. The derived authority is stored with the admission. |
| Missing enrollment, catalog entry changed, unpinned, or later generation | The retained offer and trusted catalog cannot establish the claimed source (`no_catalog_derivation` or `source_not_derived`). | Stays quarantined. |
| A record that claims another attempt's binding, or a source not derived for its own attempt | The checks above fail (`binding`, `provenance`, `parser`, `source_not_derived`). A record can never be admitted under another source's authority. | Stays quarantined. |
| Attempt retired by retention, or no retained authority | `attempt_closed`, `attempt_unbound`. | Stays quarantined. |
| A generation superseded by a later enrollment | As above; the source is marked revoked. | Admitted as evidence and never charged (`attribution_changed`), as ingest does. |

The worker's `observed_at_ms` is a claim and is not used as proof. The
chronology that is used is the server's own: the receipt that quarantined the
record (message, time) and the node sequence it acknowledged, plus the check
that no event already holds that sequence or event ID.

When an unknown-source refusal was acknowledged **before** the release, the
server kept the packet receipt alone. Reconciliation reports `refused` if
the receipt survives or `unresolved` (`history_collected`) if it was collected.
Keep any independent copy with the operator's retained evidence.

## Commands

All three use the server's vault and `DATABASE_URL`, like `aq-server serve`,
and print JSON. Records hold metadata (digests, references, counters), not
transcript text; still, keep record files on the host and do not paste them
into tasks.

```sh
# Read-only. Never migrates; every session is read-only. Works against a
# database that is not yet migrated to 0280.
aq-server observation-preflight --vault /vault --node <node-id> --records queued.json

# Read-only per-sequence report, at most 4096 sequences per call.
aq-server observation-reconcile --vault /vault --node <node-id> --from <n> --through <m>

# Examines up to --limit (1..=256) pending records after --after-sequence.
# Start at 0 and pass scanned_through to the next run with a new operation ID.
aq-server observation-recover --vault /vault --node <node-id> --operation-id <uuid> --limit 256
```

Recovery charges each admitted record as ingest does: to the node's event and
retained-bytes limits and to its attempt's quota share
(`observation_attempt_usage`). A run that would pass a limit admits nothing.

`queued.json` is a JSON array of the node's queued sealed records
(`ObservationRecord`, as the worker sends them in a batch), in any order, at
most 4096. Export it read-only from a cold-opened **copy** of the worker's
store, never from the live store.

Preflight outcomes per record: `accept`, `accept_after_enrollment` (the route
would first enroll the catalog source of a still-active attempt), `refuse`
(with the reason), `quarantine` (with `class` and `recovery`: `recoverable`
and its `evidence`, or `unprovable` and its `reason`), `acknowledged` (already
covered by the cursor; with the report's status), and `sequence_gap` (the
records do not continue the node's cursor: the server would refuse the whole
batch). The prediction uses the server's current time for expiry
(`evaluated_at_ms`) and the protocol's batch size of 32; a refusal recorded in
one batch is carried into later ones as a standing refusal.

Report statuses per sequence: `accepted`, `recovered` (with its evidence),
`quarantined` (with what recovery would do), `refused` (with the packet's
refused sources), `unresolved` (`not_acknowledged`, `history_collected`,
`acknowledged_without_evidence`).

## Production rollout

The release and the reconciliation of retained production evidence are done
by the host operator, separately from the change. Tests never use production
data. Protected CI runs `observations::quarantine` in `it_access` through the
PostgreSQL nextest shards and the published-image feature job.

1. **Hold the evidence.** Pause observation uploads to the old server.
   Confirm the worker still holds its queued records and save a cold copy.
2. **Export** the queued records read-only from the copy to `queued.json` on
   the host.
3. **Preflight with the new release's server binary**, before installing it,
   against the production database:
   `aq-server observation-preflight --node <node-id> --records queued.json`.
   It connects without migrating, refuses a database newer than itself, and
   runs read-only. Check:
   - `acknowledged_through` is the cursor you expect, and no entry is
     `sequence_gap`;
   - the totals: each record is `accept`, `accept_after_enrollment`,
     `quarantine` or `refuse`, as you expect for its source;
   - for each quarantined source, `recovery` says whether its facts can be
     accounted (`recoverable`) or will stay quarantined (`unprovable` and why).
   Save the output. Then run `observation-reconcile` over the queued range:
   every sequence is `unresolved`/`not_acknowledged` and the cursor is
   unchanged, which shows the preflight moved nothing.
4. **Release** through the updater as usual. Migration 0280 is additive; an
   older server never reads the new tables.
5. **Resume uploads** when the upgraded server is ready. Admitted records and
   records refused for missing enrollment or expired drain are committed
   before the worker can delete them on ACK.
6. **Reconcile** the queued range. Every sequence must be `accepted`,
   `quarantined` or `refused`; none `unresolved`. Compare with the preflight;
   differences come from time (a drain that expired in between) or from
   enrollments made in between.
7. **Recover** with `observation-recover` and a new operation ID. For the next
   page use `--after-sequence` with the report's `scanned_through`, and repeat
   until `scanned_through` is null. `held` lists what stays quarantined and why.
8. **Reconcile again** and keep the report as the reconciliation record:
   `recovered` facts with their evidence, `quarantined` facts with the reason
   they cannot be proven, `refused` and `unresolved` sequences. Record counts
   and identifiers, not record contents.

Before a rollback, pause uploads. Keep the cold copy and database evidence.
Resume uploads after reinstalling the release and continue at step 6.
