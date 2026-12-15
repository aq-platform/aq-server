# Observation transport cursor recovery

Compare the worker’s durable acknowledged cursor with `accepted_through` from
the authenticated `GET /v1/worker/observations/transport`. A lower server
cursor leaves a missing range from `accepted_through + 1` through the worker’s
acknowledged cursor, inclusive. The local retained range must start immediately
after the worker’s acknowledgment. A last-event timestamp alone cannot identify
a cursor gap.

## A restart while an earlier boot is pending

A server can commit an `AdvanceBoot` before the worker discovers that its
acknowledged records are missing centrally. If the worker then restarts,
the admitted boot differs from both the local and central transport boots.
Keep the pending request, owner and observation store intact. The worker
must replay the exact request and receive its matching receipt before it
can report this gap on the new registration. The server checks the retained
receipt, active owner, expected revision and next sequence against the
reported end of the outbox. A report from an earlier registration cannot
authorize recovery on the new one.

Wait for the worker to log `operation=cursor_gap` with `report accepted`.
Verify the current registration, immutable receipt, marker, acknowledged
cursor and retained range. Use the worker's actual owner revision, even
when it is one behind. If any field has changed, collect fresh evidence.
The worker keeps trying while waiting for a separate owner decision. After
that decision, the worker adopts the committed boot, advances to the current
boot and resumes delivery. Check that an original retained batch advances
the cursor beyond the authorized baseline before verifying a fresh attempt.

## Worker contract

The server exposes `POST /v1/worker/observations/transport/cursor-gap` for the
companion worker change. Send `aq_observation_admission::CursorGap` using the
current node credential. Take `node_id`, `admitted_boot_id`, `owner_id`,
`store_id`, `server_owner_revision` and `server_through` from the server status
and matching local store marker. Take `worker_owner_revision`,
`worker_acknowledged_through` and the optional inclusive `retained` range
(`first` and `last`) from durable local state. Use `retained: null` for an empty
outbox. The worker may be one owner revision behind after the server committed
`AdvanceBoot` and the worker could not adopt the reply.

Report a known gap as soon as the status and local acknowledgment disagree.
A `204` records the missing signal. `409` means the cursor or ownership
snapshot has changed, or the server cursor already covers the acknowledgment.
Fetch fresh status before retrying. The report belongs to the admitted
registration. The stall detector classifies the signal as missing until the
node delivers a batch past the recovered baseline or registers on another boot.

## Owner command

Put freshly verified `CursorGap` evidence under the `gap` key in `gap.json`.
Run the command as the installation owner.

```sh
aq run observation.transport.recover --params-file gap.json --operation-id "$operation_id" --reason "$reason"
```

The receipt records the actor, time, evidence and exact missing sequence
range. Recovery advances the baseline to `worker_acknowledged_through` and
preserves the owner state and boot receipts. An exact replay by the same owner
returns the original receipt even if the worker has since drained the outbox.
A stale snapshot or a fresh request for consistent cursors is refused.

After recovery the worker fetches status or retries its original `AdvanceBoot`
operation, then sends its retained batches from the reconciled cursor. Recovery
records the gap in `observation_cursor_recoveries`. The underlying observation
records in that range are still missing.
