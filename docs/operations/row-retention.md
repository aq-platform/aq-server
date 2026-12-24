# PostgreSQL row retention (DEP6)

2026-11-13: aligned with the rolling-records principle
([architecture 0006](../architecture/0006-records-are-rolling.md));
implementation pending. Marked **(pending)** below where the text describes the
target rather than what the job does today.

The server starts `row_retention::run` with its other maintenance jobs, runs a
pass at startup and every ten minutes, and stops it with the server. Each delete
statement has a limit of 512 rows. Related child/parent deletes share a bounded
transaction; a large backlog drains over successive ticks. The job logs
`rows_deleted` and `table` for every covered table, including zero counts.
Errors retain remaining rows for a later tick. Tests lower the limit to two.

Task-scope discovery reads at most 512 source rows from each of
`agent_launch_bindings`, `profiled_launches` and `mailbox_messages` per pass,
before joining or deduplicating them. `retention_discovery` persists a separate
primary-key cursor for each source. Empty pages wrap; inserts behind a cursor
are discovered on a later traversal, and pages containing only known scopes or
non-task mail still advance. Each page and its cursor commit atomically.
Discovery uses a 500 ms statement timeout and a 50 ms lock timeout; contention
rolls back the page and leaves its cursor for the next tick. Concurrent collectors
skip a cursor another collector holds. This replaces an output-only LIMIT after
an unbounded UNION/DISTINCT scan of all retained histories.

Inventory-v2 uses its existing independent admission lane and reserved pool.
A refused inventory transaction rolls back without replacing the last accepted
snapshot or boot template registration. Its 503 `overloaded` response carries
`Retry-After: 1`; the pinned worker (3ebb6195) resends the same operation with
backoff for at most 10 seconds and refreshes again when inventory is due. We
rely on retry to restore fresh placement evidence, rather than extending expired
inventory. Refusal logs include node, boot, operation, stage and handler/deadline
cause; database refusals include SQLSTATE in the same inventory request span.
Pool acquisition refusals include wait time, pool size and idle connections.

Graph is the task-state owner. `retention_tasks` records the first observation
of a settled task with **all** its attempts released (`holds_task = false`)
and in `finished`, `declined` or `never_granted` state. A task is settled when
Graph reports it completed, cancelled or retired **(pending: the job counts only
completed tasks today; `closed()` exists and is unused)**. A fresh Graph node
read must confirm the settled state again on the collecting pass. Open, missing,
unavailable or deleted Graph state resets that clock. Unknown or unsettled attempts
also reset it. This is a conservative age: installation, an outage or a reopen
can lengthen retention. Discovery and checks rotate through retained task scopes
in batches. An unchecked scope never authorizes deletion on a later run.

The predicates live beside the queries in
`crates/aq-server/src/row_retention.rs`; migration 0061 adds their metadata.

| Table | Age and state required for deletion |
| --- | --- |
| `observation_events` | Recorded more than 14 days ago; owning task settled for 14 days and freshly rechecked; original attempt has a durable closed observation window. At most one node's batch per pass, under the node locks used by ingestion: `nodes` FOR KEY SHARE (never FOR UPDATE, which would refuse the node's permit-authenticated terminal relay uploads with 503 overloaded) and `observation_nodes` FOR UPDATE, under which ingestion reads closed observation windows. |
| `observation_facts` | Only facts belonging to the selected eligible event batch; deleted before their parent events. |
| `observation_packets` and `observation_packet_retention` | Recorded more than 14 days ago; **every** contributing attempt has a closed window and an eligible task; no event in the packet's sequence range remains, and no quarantined record in it is still unrecovered. New packets carry their exact ledger quota charge, returned on deletion. |
| `observation_call_heads` | Original owner is fenced and its task eligible for 14 days; no original-attempt event or referencing fact remains. |
| `observation_attempt_projections` | Last record and settled-task age exceed 14 days; attempt fenced; no event or canonical call head still needs the aggregate. |
| `observation_projections` | Last record exceeds 14 days; a retained source identifies an eligible fenced owner; no lineage event or canonical call head remains. |
| `observation_sources`, `observation_source_revocations`, `observation_source_releases` | Never deleted. A source is released (one `observation_source_releases` row) when its attempt ends: it stops counting against the node's source limit (Settings, `observation-limits`), and its batches are accepted for the final drain grace only. Its events stay until the rows above remove them. |
| `observation_quarantine`, `observation_quarantine_recoveries` | Never deleted. Records ingest refused as an unknown source (no enrollment, or final drain over) are kept here before their receipt acknowledges them; recovery admits the authenticated ones ([observation quarantine](observation-quarantine.md)). |
| `observation_attempt_usage` | Never deleted. Each node's retained event count and byte charge split by attempt (migration 0261). Ingest adds under the node lock; the event and packet deletes above subtract what they remove. |
| `agent_graph_outbox` | Both `delivered` and `notification_observed` have been observed complete for seven days; original task is eligible for seven days. An independent notification consumer can therefore delay collection. |
| `playbook_outbox` | `engine_accepted` **and** `fanout_complete` observed for seven days. All consumers are done, and each producer dedupes on its own source row. The playbook drive also deletes these rows on a rolling basis (`[playbooks.retention]`, B1b); there is no namespace counter to return any more. |
| `profiled_presence_operations` (the worker heartbeat log) | Rolling, not by age: each node keeps its newest `[workers.heartbeat_log] keep` operations (default 256) and one sweep deletes at most `delete_batch` older ones (default 4096, above what 250 nodes add between sweeps), on the same 10-minute tick (`aq_row_retention::presence_operations`, migration 0127). Never deleted: an operation a head row names (the node's accepted inventory, each lease's latest report) and a receipt that has not expired. A repeat of a deleted operation id finds no receipt, is judged as a new report and is refused by the sequence the node snapshot or the lease head keeps. UPDATE and an ordinary DELETE are still refused by the trigger. |
| `review_owner_outbox` | `acknowledged` observed for seven days; decision no longer pending; subject task freshly confirmed settled for seven days with no unsettled attempt. Finality and operation receipts remain. |
| `terminal_outbox` | `acknowledged` observed for seven days; original task settled for seven days. Pending or unacknowledged commands remain. |
| `terminal_subscriptions`, `terminal_control_acl` | Expiry and original task settlement both more than seven days ago. |
| `terminal_input_receipts` | Task settled for seven days; deadline and last update older than seven days; final disposition `applied`, `delivery_unknown`, `expired` or `rejected`. Pending/injecting input stays. |
| `terminal_operations` | Created more than seven days ago and original task settled for seven days, closing the ended session's replay window. |
| `terminal_sessions` | Last observation and original task settlement older than seven days; all terminal operations, receipts, ACLs, subscriptions and outbox children gone. Task settlement is a conservative bound on session end. |
| `session_inspection_acl` | Expired for seven days; no retained terminal has that session identity. |
| `mailbox_messages` | Message and owning-task settlement older than 30 days, plus a read receipt older than 30 days **or** expired exact-session recipient (released attempt). There is no arbitrary message TTL in the current schema; unread task mail stays. Global-supervisor originals, reserved mail members and associated supervisor replies stay authoritative and are excluded. |
| `mailbox_messages` (supervisor threads, persistent sessions) | Each supervisor conversation and inbox thread keeps its newest `mail_retained_messages` (Setting, group `supervisor`; default 5000) and loses the older rows, oldest first, up to one batch per thread per pass. Mail an attempt received or read stays. Mail is never refused for want of room. `supervisor_inbox_receipts` and `supervisor_posts` rows go with their message. |
| `supervisor_digests` (persistent sessions) | Each supervisor keeps its newest `mail_retained_messages` digest records (one per composition, delivered or not) and loses the older ones, at each digest tick. The inbox message a record names rolls with the supervisor mail above. |
| `mailbox_receipts`, `mailbox_deliveries` | Children of eligible messages, each with its own batch limit. `retention_ready_at_ms` preserves the eligibility decision while child deletion spans multiple passes; every pass still rechecks the task. |
| `intelligence_observations` | Received more than 30 days ago and explicit expiry elapsed; operator observations are eligible directly, worker observations additionally require their original task settled for 30 days. |
| `intelligence_node_snapshots` | Keep the latest per node. The current schema uses `node_id` as its primary key and replaces that row in place, so **every stored row is the latest** and the deletion count is zero. |

Observation ingestion checks `retention_closed_attempts` under its existing node
lock before accepting any old or new packet. Closed attempts cannot recreate
pruned accounting history. Node sequence watermarks remain, one per node, so
deletion never resets a sequence or reuses an observation identity namespace.
Source bindings, source revocations and transport receipts leave 14 days after
their task settles **(pending; proposed default)**. A newly admitted attempt
gets its own window. Ordinary observation updates/deletes still fail: only the
retention transaction's local setting enables history deletion.

Packet metadata is backfilled from the retained receipt sequence ranges when
migration 0061 is applied. Historical packets did not store their exact quota
charge, so that conservative legacy charge remains reserved; new packets return
their full exact charge. This does not keep their historical row bodies on disk.
**(Pending:** the ledger counts live rows instead of charging a lifetime quota,
so no charge needs returning and the legacy reservation goes away.)

Mailbox cursors stay while their mailbox exists. Mail operation receipts are
kept for 7 days after their message is deleted **(pending; proposed default)**,
so a retry inside that window does not recreate its body; a later repeat is
handled as architecture 0006 §1 point 4 says. The job does not yet delete
execution and settlement records (spec 0008 phase B), source retention handles
(SBX24), global-supervisor conversations or the other stores listed in
architecture 0006 §4. Each is added to this job, or deleted on insert, when its
deletion is built; 0006 lists its rule.
Autovacuum remains enabled. Normal periodic `VACUUM (ANALYZE)` can refresh planner
statistics and reuse freed space; this job does not run `VACUUM FULL` or block
normal work to shrink database files.

Run the database fixtures with the URL printed by `scripts/test-db`:

```sh
DATABASE_URL=postgres://postgres:test@127.0.0.1:55432/postgres \
CARGO_INCREMENTAL=0 D1A_CHECK='cargo test --locked --offline -p aq-server --test row_retention' \
D1A_CARGO_LOG=/tmp/dep6-retention-tests.log \
aq test docs/implementation/D1a-checks/run_cargo.py -q
```

The existing AQ pytest subprocess wrapper supplies the test semaphore, two Cargo
build jobs and two Rust test threads. Tests use fake task state and explicit
clock values, with no sleeps, large writes or external services.

## Node observation quota

The node limits in Settings (`observation-limits`: `max_events_per_node`,
`max_retained_bytes_per_node`, `max_sources_per_node`) are consumed and
released as follows (`aq_row_retention::observation_quota`):

- **Consumed** by ingest: each accepted batch adds its events and byte charge
  to the node's retained totals (`observation_nodes.event_count`,
  `retained_bytes`) and to its attempts' shares (`observation_attempt_usage`;
  a packet's bytes go to its attempt when it has exactly one). Enrolling a
  source adds its size to the node's bytes and counts against the source limit.
- **Released at attempt end**: when an attempt's source on the node is released
  (`observation_source_releases`, written by the stall sweep, by enrollment,
  and by an ingest whose batch would otherwise pass a limit), the attempt's
  share stops counting. Its history stays readable. A node whose quota is full
  of ended attempts' history therefore recovers on its next batch, without an
  operator raising the limit. Final-drain events are charged only to the
  retained total, including when the same batch carries live events. Before
  0261 the event count only went down when
  the deletes above ran (task completed and settled for 14 days), so a busy
  node stayed refused (`observation_quota_exhausted`) indefinitely.
- **Returned by row retention**: the deletes above subtract from the totals and
  from the attempt's share.
- **Not reset by a worker boot**: a new boot keeps the node's history and the
  quota it uses.

Mixed-attempt packets, source enrollment bytes and packets charged before
0261 count until row retention returns them. `worker.list` (`/api/workers`)
shows each node's `observation_quota`: `used` (what admission counts),
`retained` and `limit` for events and bytes, live sources, and `next_release`
(the live attempt whose end releases the most).

The supervisor digest reports `observation_quota_exhausted` when a node's
live event or byte usage reaches its limit or a recent observation request
hit an admission quota. The worker can retry the same batch. If retained
history exceeds the limit and release has made room, the digest reports
`observation_quota_released` and includes both totals. The stall ladder
treats exhausted observation quota as unavailable evidence.

The 404 POSTs to an unmatched route seen alongside the quota refusals
(platform.diagnostics, 2026-12-10, about every 100-200 s, worker unknown) are
not traced to aq-worker telemetry here. The server mounts all three worker
telemetry routes (`/v1/worker/observations/batch`, `/vm-time` and
`/transport`, `crates/aq-server/src/lib.rs` worker router). The aq-worker
client is not in this repository, and the fallback (`not_found`) authenticates
no one, so a 404 carries no node identity. Attributing them needs the worker's
request log or a node identity on 404 diagnostics (follow-up).
