# December 11 admission overload

The incident report records about 30 deadline refusals from 08:05 to 08:07 UTC, followed by recovery around 08:08. Control, environment readiness, inventory, host terminals, terminal upload and attempt conversations were affected. Both worker nodes reported observation gaps. Similar bursts were reported around 02:4x UTC on December 11 and 17:xx UTC on December 10. PostgreSQL showed no lock waits in the supplied evidence. The reported slow statements were the storage upsert, the first-ready insert and the supervisor list.

- The fleet-performance sampler woke on each UTC minute boundary. A tick could read a 64-task Graph ready page for each of up to 16 projects, and scheduling polls could enqueue the same tasks between ticks. Each first-ready insert looked up the historical project binding for every row before the uniqueness check discarded evidence it already held. The sampler and writer used general database connections.
- The notification runtime samples central storage every 60 seconds, queries `pg_database_size` and upserts the `central` report. Legacy intelligence inventory also runs that upsert, with a node subject, inside the inventory transaction. Both paths rewrote an existing row for every sample. The inventory transaction used the general pool. Typed `inventory-v2` already had its own presence pool and did not call this upsert.
- The supervisor list runs on `GET /api/supervisors`. It counted unread mail and looked up the newest audit entry per supervisor through a view that joined the supervisor table again. On the measured plan it rescanned receipts and sorted the actor's audit history per supervisor. The digest tick is a separate minute job that reads some of the same history. Its overload deferral was recorded during the incident. The evidence does not include a supervisor list request timestamp or a wait-event trace that would identify which job started the production burst.

These are sources of concurrent PostgreSQL work across the request budgets. Control and environment readiness have a 5-second budget, observation ingress has 8 seconds, and relay upload has 3.75 seconds from arrival. The worker routes already use reserved database sessions. They still share the PostgreSQL CPU and storage with reporter sessions, so an instance-wide slowdown can consume those budgets even with free worker connections.

The fleet sampler runs at second 10 of the minute. It, the first-ready writer, the legacy inventory handler, the central sampler, digest composition and the supervisor list query share two sessions with the application name `aq-background-reports`. Their pool allows 1 second for acquisition, 2 seconds per statement and a 250 ms session lock timeout. Digest writes use the bridge transaction's 500 ms lock timeout. First-ready writes continue to use at most one writer, one ready page per write and 32 pending or running pages per server. Storage changes publish immediately, while identical samples refresh the stored timestamp at most once a minute. The upsert compares incoming clocks with the stored clock to reject older samples.

`platform.diagnostics` retains warnings with the report job or SQL statement and elapsed time. First-ready warnings include the page size and time spent waiting for the writer. Deadline refusals include the admission lane and elapsed time. The PostgreSQL connection watch names the report pool separately, so a future burst can be correlated with report work and the affected request budgets.

## Local PostgreSQL plans

Compared the previous and current SQL using `EXPLAIN (ANALYZE, BUFFERS, WAL, TIMING OFF)` on PostgreSQL 15.19 after applying migrations through 0265. The fixture was analyzed, and each write plan was run in a rolled-back transaction. These elapsed times describe a single synthetic comparison.

| Statement and fixture | Previous plan | Current plan |
| --- | --- | --- |
| `node_storage_reports` with an identical sample within a minute | One conflict and an update. Two WAL records, 126 bytes. | The conflict filter skipped the update. One WAL record, 54 bytes. |
| `performance_task_first_ready` with a 64-task page, 56 replays and 8 new tasks across 4 clocks. The fixture had 4,096 retained clocks and 1,024 binding revisions. | 64 binding-history scans and 56 insert conflicts. Eight rows inserted in 57.0 ms. | Primary-key probes skipped the replays. Four binding-history scans, zero insert conflicts and the same eight inserts in 1.3 ms. |
| Supervisor list with 17 supervisors, 1,000 inbox rows per supervisor, 15,300 receipts and 12,000 audit rows per supervisor | 17 full receipt scans. Each audit lookup read and sorted 12,000 rows. Execution took 2,380.3 ms. | Read receipts were hashed once. Each audit lookup read two rows from the existing backward index scan. Execution took 10.8 ms. |

Repeating with `plan_cache_mode = force_generic_plan` gave the same conflict and scan counts and the same backward audit index scan. The two supervisor list statements returned byte-identical JSON for all 17 fixture supervisors.

## Regression coverage

The focused aq-server unit run passed seven tests. Three exercised PostgreSQL 15.19.

- `records_only_novel_tasks_in_the_workspace_at_their_first_ready_clock` checks replays, shared clocks and the workspace binding at intake.
- `storage_upsert_bounds_unchanged_refreshes_and_publishes_pressure_changes` checks the refresh interval, pressure changes and stale samples.
- `minute_commit_is_atomic_across_failure_concurrency_and_replay` checks that partial and concurrent samples leave a single committed fleet minute.

The integration run passed 32 PostgreSQL tests with `project_environments` enabled. It ran 12 tests in `it_dashboard` from `terminal_output_poll` and `supervisor_turns::stream`, 14 in `it_access` from worker environments, inventory and observation ingress, and 6 in `it_playbook::supervisor_digest`.

- `worker_control_and_upload_survive_report_saturation_and_upload_remains_visible` holds every report and general connection. Control, environment readiness and terminal upload still return HTTP 200.
- `worker_route_requires_node_credentials_and_rejects_wrong_packet_scope` holds every report connection while an authenticated observation batch receives a valid receipt.
- `installed_inventory_is_current_boot_bound_does_not_authorize_keys_and_legacy_feedback_refuses` verifies a retryable refusal with every report connection held, then records the storage report after the pool is available.
- `list_matches_the_dashboard_contract` verifies unread receipts and the newest audit row with the existing dashboard response shape.

Three existing admission regressions also passed. `worker_boot_burst_is_admitted_without_overloaded_refusals` and `uploads_refused_beyond_the_bounds_are_delivered_by_retry_after` exercise admission timing. `observation_retention_does_not_block_terminal_relay_node_locks` exercises relay progress against PostgreSQL while observation retention is active.
