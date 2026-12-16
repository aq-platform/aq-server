# December 11 terminal upload refusals (task e7a3c915)

On deployed main 9d4b2e43, workers again got HTTP 503 from
`POST /v1/terminal-relay/upload`. The supervisor digest at 17:16Z flagged six live
attempts with `telemetry_ingress_refused`. That signal is server-wide
(`Admission::telemetry_degraded`): one refused upload within the grace window
marks every live attempt. So the six flags record a refusal burst, not six
separate faults.

## Root cause

Every upload transaction runs on the `aq-terminal-upload` pool. Before this
change, its sessions set `lock_timeout=100ms` and `statement_timeout=750ms`
(the shared `terminal()` waits). An upload row-locks its attempt
(`execution_attempts` and `profiled_authority_hot`, `FOR UPDATE`, through
`authority::load_locked`) in two or three transactions: the ledger apply, the
output observation and, for a delegated runner, each permit recheck.

A node's observation batch (`observations::unbound_attempts`) row-locks every
attempt it carries in the same way. It then takes the node's
`observation_nodes` row, which another batch of the node or row retention may
hold. The observation pool allows that wait up to 2 s. During the wait, all of
the node's attempt rows stay locked. More attempts on a node mean larger
batches and longer holds. Uploads gave up after 100 ms with SQLSTATE 55P03.
`error::db` maps that to `AppError::Busy` (503 `overloaded`, "row lock
contended"), even though the upload still had more than 3.6 s of its 3.75 s
admission budget. The admission counter recorded these refusals only as
`unavailable`.

`eight_attempts_upload_while_an_observation_batch_holds_their_rows` in
`it_dashboard` reproduces this. It runs eight running attempts on one node,
with a batch that holds their rows for about 500 ms. On the old code, 12 of 16
uploads were refused. With only the pool's waits reverted, the same test
reports `{"database_busy": 12}`.

## Fix

- The upload pool waits up to 1.5 s for a lock (statement timeout 2.5 s,
  acquire 1 s). The admission deadline (3.75 s from arrival) still bounds the
  whole request. The human terminal and terminal data pools keep 100 ms.
- The terminal `begin` and the terminal row load map database errors through
  `error::db`. An exhausted pool or a lock timeout there is now a retryable 503
  with `Retry-After`, not a 500.
- Relay endpoint 5xx refusals carry a typed reason. It keys
  `terminal_upload_refused_total` in `platform.diagnostics`, the `terminal
  upload refused by its handler` warning and the `telemetry ingress refused`
  log. The reasons are `queue_full`, `queue_timeout`, `deadline`,
  `database_busy`, `runtime_owner_changed`, `relay_unavailable`,
  `handler_deadline` and `handler_error`.

An upload that is still shed is a 503 with `Retry-After: 5`. The test checks
that the same upload is delivered when retried.

## Relation to other tasks

- 0890c907…e309 and 5b0e2c71 worked on admission capacity (lanes, queues,
  deadlines) and on background PostgreSQL load (see
  `2026-12-11-admission-overload.md`). Neither changed the upload pool's
  100 ms lock timeout, so this path stayed open.
- d71e4a92 (readiness failing, idle-in-transaction sessions, pool
  exhaustion): the upload refusals reproduced here are row-lock timeouts with
  free upload connections and no readiness gate on the route. That is a
  different root cause, fixed here. A session left idle in a transaction while
  it holds an attempt row would cause the same symptom. Such a hold is ended by
  the holder's own `idle_in_transaction_session_timeout`, which is d71e4a92's
  concern.
